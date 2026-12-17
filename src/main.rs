#![windows_subsystem = "windows"]

mod config;
mod gateway;
mod gui;
mod ipc;
mod locale;
mod route_manager;
mod traffic;

use parking_lot::{Mutex, RwLock};
use std::net::TcpListener;
use std::process::{Child, Command};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use tray_icon::menu::{Menu, MenuItem};
use tray_icon::{Icon, TrayIconBuilder};

use crate::config::{
    ROUTE_MAX_ATTEMPTS, ROUTE_RETRY_INTERVAL, RouteItem, RouteStatus, load_config, save_config,
};
use crate::gateway::{
    GatewayOption, NetworkChangeWatcher, apply_default_gateway_metric,
    detect_active_default_ipv4_adapter, diff_gateways, discover_gateways,
};
use crate::gui::{SharedState, SimplerouteApp, format_traffic};
use crate::ipc::{
    GatewayRefreshSummary, IpcClient, IpcCommand, IpcResponse, StateSnapshot,
    generate_session_token, read_request, write_response,
};
use crate::locale::Language;
use crate::route_manager::{RouteTableSnapshot, add_route, delete_route, format_cidr};
use crate::traffic::{SpeedCalculator, list_network_interfaces};

/// 从内嵌 PNG 解码系统托盘图标
fn create_default_icon() -> Icon {
    let png_bytes = include_bytes!("img/logo32.png");
    let decoder = png::Decoder::new(&png_bytes[..]);
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).unwrap();
    let rgba = buf[..info.buffer_size()].to_vec();
    Icon::from_rgba(rgba, info.width, info.height).unwrap()
}

/// 从内嵌 PNG 解码窗口图标（仅 `--ui` 子进程使用）
fn load_window_icon() -> egui::IconData {
    let png_bytes = include_bytes!("img/logo64.png");
    let decoder = png::Decoder::new(&png_bytes[..]);
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).unwrap();
    let rgba = buf[..info.buffer_size()].to_vec();
    egui::IconData {
        rgba,
        width: info.width,
        height: info.height,
    }
}

/// 主窗口标题（守护进程用于查找已打开的 UI 窗口并前置）
pub fn main_window_title(lang: Language) -> &'static str {
    lang.t(
        "Simpleroute 静态路由托盘管理器",
        "Simpleroute Route Manager",
    )
}

/// 提示 Windows 修剪当前进程工作集，将初始化阶段产生的一次性冷内存页归还系统。
#[cfg(target_os = "windows")]
fn trim_process_working_set() {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn SetProcessWorkingSetSize(
            h_process: *mut c_void,
            dw_minimum_working_set_size: usize,
            dw_maximum_working_set_size: usize,
        ) -> i32;
    }

    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// 尝试将已存在的 UI 子进程窗口前置激活
#[cfg(target_os = "windows")]
fn focus_existing_ui_window(title: &str) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SW_RESTORE, SetForegroundWindow, ShowWindow,
    };

    let wide: Vec<u16> = std::ffi::OsStr::new(title)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), wide.as_ptr());
        if hwnd != 0 {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
            return true;
        }
    }
    false
}

/// 判断一条静态路由所配置的网关在当前本机活跃网卡列表中是否存在（IPv4）
pub fn is_route_gateway_available(route: &RouteItem, gateways: &[GatewayOption]) -> bool {
    if let Some(ref guid) = route.adapter_guid {
        return gateways
            .iter()
            .any(|g| &g.adapter_guid == guid && g.has_ipv4());
    }
    gateways
        .iter()
        .any(|g| g.ipv4_gateway.as_deref() == Some(route.gateway.as_str()))
}

/// 根据路由绑定的网卡 GUID 查找当前 IPv4 接口索引
pub fn resolve_route_if_index(route: &RouteItem, gateways: &[GatewayOption]) -> Option<u32> {
    if let Some(ref guid) = route.adapter_guid {
        if let Some(gw) = gateways.iter().find(|g| &g.adapter_guid == guid) {
            return Some(gw.ipv4_if_index);
        }
    }
    gateways
        .iter()
        .find(|g| g.ipv4_gateway.as_deref() == Some(route.gateway.as_str()))
        .map(|g| g.ipv4_if_index)
}

/// 从 `SharedState` 构造可跨进程传输的快照
fn build_snapshot(state: &Arc<RwLock<SharedState>>) -> StateSnapshot {
    let guard = state.read();
    let route_statuses = guard
        .config
        .routes
        .iter()
        .map(|r| (r.id.clone(), r.status.clone()))
        .collect();
    StateSnapshot {
        config: guard.config.clone(),
        route_statuses,
        current_rx_speed: guard.current_rx_speed,
        current_tx_speed: guard.current_tx_speed,
        gateways: guard.gateways.clone(),
        active_default_adapter_guid: guard.active_default_adapter_guid.clone(),
        interfaces: guard.interfaces.clone(),
        lang: guard.lang,
    }
}

/// 守护进程单实例互斥锁守卫，防止重复启动多个托盘实例竞争配置与路由表
#[cfg(target_os = "windows")]
struct SingleInstanceGuard {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(target_os = "windows")]
impl SingleInstanceGuard {
    fn acquire() -> Option<Self> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
        use windows_sys::Win32::System::Threading::CreateMutexW;

        let name: Vec<u16> = std::ffi::OsStr::new("Local\\SimplerouteDaemonSingletonMutex")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if handle == 0 {
                return None;
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return None;
            }
            Some(Self { handle })
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

/// 异步在系统右下角弹出桌面通知气泡（通过单条后台队列串行派发，避免阻塞主循环或 IPC）
fn show_notification(title: &str, body: &str, timeout_ms: i32) {
    static NOTIFY_TX: OnceLock<mpsc::Sender<(String, String, i32)>> = OnceLock::new();
    let tx = NOTIFY_TX.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<(String, String, i32)>();
        let _ = thread::Builder::new()
            .name("notify-worker".to_string())
            .spawn(move || {
                while let Ok((t, b, ms)) = receiver.recv() {
                    let _ = notify_rust::Notification::new()
                        .summary(&t)
                        .body(&b)
                        .timeout(ms)
                        .show();
                }
            });
        sender
    });
    let _ = tx.send((title.to_string(), body.to_string(), timeout_ms));
}

/// 判断一条未启用的静态路由是否关联到本次新上线或网关变更的 IPv4 网络接口
pub fn match_changed_gateway_for_route<'a>(
    route: &RouteItem,
    changed_ipv4_gateways: &[&'a GatewayOption],
) -> Option<&'a GatewayOption> {
    if let Some(ref guid) = route.adapter_guid {
        return changed_ipv4_gateways
            .iter()
            .copied()
            .find(|g| &g.adapter_guid == guid && g.has_ipv4());
    }
    changed_ipv4_gateways
        .iter()
        .copied()
        .find(|g| g.ipv4_gateway.as_deref() == Some(route.gateway.as_str()))
}

/// 构造静态路由自动激活时的气泡文案
fn format_auto_activated_body(details: &[(String, String, String)], lang: Language) -> String {
    if details.len() == 1 {
        let (name, cidr, gw) = &details[0];
        match lang {
            Language::Zh => format!(
                "检测到关联网关已上线，已自动激活静态路由：[{}] ({} -> {})",
                name, cidr, gw
            ),
            Language::En => format!(
                "Associated gateway is online; auto-activated static route: [{}] ({} -> {})",
                name, cidr, gw
            ),
        }
    } else {
        let items: Vec<String> = details
            .iter()
            .map(|(name, cidr, gw)| format!("[{}] ({} -> {})", name, cidr, gw))
            .collect();
        match lang {
            Language::Zh => format!(
                "检测到关联网关已上线，已自动激活 {} 条静态路由：\n{}",
                details.len(),
                items.join("\n")
            ),
            Language::En => format!(
                "Associated gateway is online; auto-activated {} static routes:\n{}",
                details.len(),
                items.join("\n")
            ),
        }
    }
}

/// 刷新本机网关与网卡列表，并将动态变化同步到所有绑定网卡的路由与默认出口
///
/// 当检测到网络接口变化时：
/// - 自动在右下角弹出网络接口变化气泡（`notify_on_change == true`）
/// - 若变化/新上线的接口对应静态路由表中的未启用路由，自动激活该路由并弹出激活气泡
/// - 可选传入已扫描好的 `pre_discovered`，避免事件触发后重复调用 `GetAdaptersAddresses`
pub fn refresh_gateways_and_sync(
    state: &Arc<RwLock<SharedState>>,
    force_apply_default_metric: bool,
    notify_on_change: bool,
    pre_discovered: Option<(Vec<GatewayOption>, Option<String>)>,
) -> GatewayRefreshSummary {
    let (gateways, mut active_default) = match pre_discovered {
        Some(pair) => pair,
        None => {
            let gws = discover_gateways();
            let def = detect_active_default_ipv4_adapter(&gws);
            (gws, def)
        }
    };
    let interfaces = list_network_interfaces(&gateways);

    let mut routes_to_rebuild: Vec<(String, String, String, RouteItem, Option<u32>)> = Vec::new();
    let mut routes_to_activate: Vec<(RouteItem, Option<u32>)> = Vec::new();
    let mut updated_route_names: Vec<String> = Vec::new();
    let mut auto_activated_route_names: Vec<String> = Vec::new();
    let mut auto_activated_details: Vec<(String, String, String)> = Vec::new();
    let preferred_default_guid: Option<String>;
    let mut should_apply_metric = false;
    let network_diff;
    let lang;

    {
        let mut guard = state.write();
        lang = guard.lang;
        let now = Instant::now();
        let mut config_changed = false;

        network_diff = diff_gateways(&guard.gateways, &gateways);
        let changed_ipv4_gws = network_diff.active_changed_ipv4_gateways();

        guard.gateways = gateways.clone();
        guard.interfaces = interfaces;
        guard.active_default_adapter_guid = active_default.clone();
        preferred_default_guid = guard.config.default_gateway_adapter_guid.clone();

        for route in guard.config.routes.iter_mut() {
            // 兼容老配置：未绑定网卡 GUID 时，若当前网关匹配某张本机网卡则自动补齐绑定
            if route.adapter_guid.is_none() {
                if let Some(matched) = gateways
                    .iter()
                    .find(|g| g.ipv4_gateway.as_deref() == Some(route.gateway.as_str()))
                {
                    route.adapter_guid = Some(matched.adapter_guid.clone());
                    route.adapter_name = Some(matched.adapter_short_label(lang));
                    config_changed = true;
                }
            }

            // 未启用的路由：若本次新上线或网关变更的接口正是该路由关联的网关，则自动激活
            if !route.enabled
                && let Some(matched_gw) = match_changed_gateway_for_route(route, &changed_ipv4_gws)
                && let Some(ref latest_v4) = matched_gw.ipv4_gateway
            {
                let short_label = matched_gw.adapter_short_label(lang);
                route.adapter_guid = Some(matched_gw.adapter_guid.clone());
                route.adapter_name = Some(short_label);
                route.gateway = latest_v4.clone();
                route.enabled = true;
                route.status = RouteStatus::Verifying;
                route.retry_attempts = 1;
                route.next_retry_at = Some(now + ROUTE_RETRY_INTERVAL);
                route.suppress_rebuild_notice = true;
                config_changed = true;

                auto_activated_route_names.push(route.name.clone());
                auto_activated_details.push((
                    route.name.clone(),
                    format_cidr(&route.target, &route.mask),
                    route.gateway.clone(),
                ));
                routes_to_activate.push((route.clone(), Some(matched_gw.ipv4_if_index)));
                continue;
            }

            if let Some(ref guid) = route.adapter_guid {
                if let Some(gw) = gateways.iter().find(|g| &g.adapter_guid == guid) {
                    let short_label = gw.adapter_short_label(lang);
                    if route.adapter_name.as_deref() != Some(short_label.as_str()) {
                        route.adapter_name = Some(short_label);
                        config_changed = true;
                    }

                    if let Some(ref latest_v4) = gw.ipv4_gateway {
                        if route.gateway != *latest_v4 {
                            let old_gw = route.gateway.clone();
                            route.gateway = latest_v4.clone();
                            config_changed = true;
                            updated_route_names.push(route.name.clone());

                            if route.enabled {
                                route.status = RouteStatus::Verifying;
                                route.retry_attempts = 1;
                                route.next_retry_at = Some(now + ROUTE_RETRY_INTERVAL);
                                route.suppress_rebuild_notice = true;
                                routes_to_rebuild.push((
                                    route.target.clone(),
                                    route.mask.clone(),
                                    old_gw,
                                    route.clone(),
                                    Some(gw.ipv4_if_index),
                                ));
                            }
                        }
                    }
                }
            }

            // 如果配置的网关当前在系统中不存在，保持关闭（不可开启）状态
            if route.enabled && !is_route_gateway_available(route, &gateways) {
                route.enabled = false;
                route.status = RouteStatus::Inactive;
                route.reset_retry_state();
                config_changed = true;
            }
        }

        if let Some(ref pref) = preferred_default_guid {
            if force_apply_default_metric || active_default.as_deref() != Some(pref.as_str()) {
                // 仅当目标网卡当前在线且具备 IPv4 网关时才下发 Metric
                if gateways
                    .iter()
                    .any(|g| &g.adapter_guid == pref && g.has_ipv4())
                {
                    should_apply_metric = true;
                }
            }
        }

        if config_changed {
            let _ = save_config(&guard.config);
        }
    }

    // 在锁外执行自动激活的静态路由下发（若刚连上网卡瞬态未就绪，短退避补发一次）
    if !routes_to_activate.is_empty() {
        thread::spawn(move || {
            for (new_route, if_idx) in routes_to_activate {
                if add_route(&new_route, if_idx).is_err() {
                    thread::sleep(Duration::from_millis(500));
                    let _ = add_route(&new_route, if_idx);
                }
            }
        });
    }

    // 在锁外执行动态网关变更导致的路由删除与重建（串行顺序执行，避免多条路由并发起大量线程）
    if !routes_to_rebuild.is_empty() {
        thread::spawn(move || {
            for (target, mask, old_gw, new_route, if_idx) in routes_to_rebuild {
                let _ = delete_route(&target, &mask, Some(&old_gw));
                if add_route(&new_route, if_idx).is_err() {
                    thread::sleep(Duration::from_millis(500));
                    let _ = add_route(&new_route, if_idx);
                }
            }
        });
    }

    // 在锁外应用默认出口跃点数并回读最新生效状态
    let mut default_metric_error = None;
    if should_apply_metric {
        match apply_default_gateway_metric(preferred_default_guid.as_deref(), &gateways) {
            Ok(()) => {
                active_default = detect_active_default_ipv4_adapter(&gateways);
                state.write().active_default_adapter_guid = active_default;
            }
            Err(e) => {
                default_metric_error = Some(e);
            }
        }
    }

    // 在锁外弹出右下角系统气泡通知
    if notify_on_change {
        if !network_diff.is_empty() {
            let title = lang.t(
                "🌐 Simpleroute 网络接口变化",
                "🌐 Simpleroute Network Changed",
            );
            let body = network_diff.format_notification_body(lang);
            show_notification(title, &body, 5000);
        }

        if !auto_activated_details.is_empty() {
            let title = lang.t(
                "✅ Simpleroute 静态路由已自动激活",
                "✅ Simpleroute Route Auto-Activated",
            );
            let body = format_auto_activated_body(&auto_activated_details, lang);
            show_notification(title, &body, 5000);
        }

        if !updated_route_names.is_empty() {
            let names = updated_route_names.join("、");
            let title = lang.t(
                "🔄 Simpleroute 网关已动态更新",
                "🔄 Simpleroute Gateway Updated",
            );
            let body = if lang == Language::Zh {
                format!("检测到网卡网关变更，已自动同步路由：[{}]", names)
            } else {
                format!("Gateway change detected; synced routes: [{}]", names)
            };
            show_notification(title, &body, 4000);
        }
    }

    GatewayRefreshSummary {
        gateway_count: gateways.len(),
        updated_route_names,
        auto_activated_route_names,
        default_metric_error,
    }
}

/// 守护进程处理来自 UI 子进程的 IPC 指令
fn handle_ipc_command(state: &Arc<RwLock<SharedState>>, cmd: IpcCommand) -> IpcResponse {
    match cmd {
        IpcCommand::GetSnapshot => IpcResponse::ok_snapshot(build_snapshot(state)),

        IpcCommand::SetSelectedInterface { interface_name } => {
            {
                let mut guard = state.write();
                guard.config.selected_interface_name = interface_name;
                let _ = save_config(&guard.config);
            }
            IpcResponse::ok_snapshot(build_snapshot(state))
        }

        IpcCommand::SetAlarmEnabled { enabled } => {
            {
                let mut guard = state.write();
                guard.config.enable_alarm = enabled;
                let _ = save_config(&guard.config);
            }
            IpcResponse::ok_snapshot(build_snapshot(state))
        }

        IpcCommand::SetAlarmLimit { limit_mb } => {
            {
                let mut guard = state.write();
                guard.config.alarm_limit_mb = limit_mb;
                let _ = save_config(&guard.config);
            }
            IpcResponse::ok_snapshot(build_snapshot(state))
        }

        IpcCommand::RefreshGateways {
            force_apply_default_metric,
        } => {
            let summary = refresh_gateways_and_sync(state, force_apply_default_metric, true, None);
            IpcResponse::ok_refresh(build_snapshot(state), summary)
        }

        IpcCommand::SetDefaultGateway { adapter_guid } => {
            let gateways = state.read().gateways.clone();
            match apply_default_gateway_metric(adapter_guid.as_deref(), &gateways) {
                Ok(()) => {
                    let new_active = detect_active_default_ipv4_adapter(&gateways);
                    {
                        let mut guard = state.write();
                        guard.config.default_gateway_adapter_guid = adapter_guid;
                        guard.active_default_adapter_guid = new_active;
                        let _ = save_config(&guard.config);
                    }
                    IpcResponse::ok_snapshot(build_snapshot(state))
                }
                Err(e) => IpcResponse::err(e),
            }
        }

        IpcCommand::AddRoute { route } => {
            {
                let mut guard = state.write();
                let exists = guard
                    .config
                    .routes
                    .iter()
                    .any(|r| r.target == route.target && r.mask == route.mask);
                if exists {
                    let lang = guard.lang;
                    return IpcResponse::err(lang.t(
                        "目标网段已经存在配置列表中",
                        "Target subnet already exists in the configurations",
                    ));
                }
                guard.config.routes.push(route);
                let _ = save_config(&guard.config);
            }
            IpcResponse::ok_snapshot(build_snapshot(state))
        }

        IpcCommand::UpdateRoute {
            id,
            name,
            target,
            mask,
            gateway,
            adapter_guid,
            adapter_name,
        } => {
            let mut rebuild_task: Option<(String, String, String, RouteItem, Option<u32>)> = None;
            {
                let mut guard = state.write();
                let duplicate = guard
                    .config
                    .routes
                    .iter()
                    .any(|r| r.id != id && r.target == target && r.mask == mask);
                if duplicate {
                    let lang = guard.lang;
                    return IpcResponse::err(lang.t(
                        "目标网段已存在于其他路由配置中",
                        "Target subnet already exists in another route",
                    ));
                }
                let cached_gateways = guard.gateways.clone();
                if let Some(route) = guard.config.routes.iter_mut().find(|r| r.id == id) {
                    let old_target = route.target.clone();
                    let old_mask = route.mask.clone();
                    let old_gw = route.gateway.clone();
                    let route_params_changed =
                        old_target != target || old_mask != mask || old_gw != gateway;

                    route.name = name;
                    route.target = target;
                    route.mask = mask;
                    route.gateway = gateway;
                    route.adapter_guid = adapter_guid;
                    route.adapter_name = adapter_name;

                    if route.enabled && route_params_changed {
                        route.status = RouteStatus::Verifying;
                        route.retry_attempts = 1;
                        route.next_retry_at = Some(Instant::now() + ROUTE_RETRY_INTERVAL);
                        let if_idx = resolve_route_if_index(route, &cached_gateways);
                        rebuild_task = Some((old_target, old_mask, old_gw, route.clone(), if_idx));
                    }
                }
                let _ = save_config(&guard.config);
            }
            if let Some((old_t, old_m, old_g, new_route, if_idx)) = rebuild_task {
                thread::spawn(move || {
                    let _ = delete_route(&old_t, &old_m, Some(&old_g));
                    let _ = add_route(&new_route, if_idx);
                });
            }
            IpcResponse::ok_snapshot(build_snapshot(state))
        }

        IpcCommand::ToggleRoute { id, enabled } => {
            {
                let mut guard = state.write();
                let lang = guard.lang;
                let cached_gateways = guard.gateways.clone();
                if let Some(route) = guard.config.routes.iter_mut().find(|r| r.id == id) {
                    if enabled && !is_route_gateway_available(route, &cached_gateways) {
                        route.enabled = false;
                        route.status = RouteStatus::Inactive;
                        route.reset_retry_state();
                    } else {
                        route.enabled = enabled;
                        route.reset_retry_state();
                        if enabled {
                            if let Some(ref guid) = route.adapter_guid {
                                if let Some(gw) =
                                    cached_gateways.iter().find(|g| &g.adapter_guid == guid)
                                {
                                    if let Some(ref latest_v4) = gw.ipv4_gateway {
                                        route.gateway = latest_v4.clone();
                                    }
                                    route.adapter_name = Some(gw.adapter_short_label(lang));
                                }
                            }
                            route.status = RouteStatus::Verifying;
                            route.retry_attempts = 1;
                            route.next_retry_at = Some(Instant::now() + ROUTE_RETRY_INTERVAL);
                            let route_clone = route.clone();
                            let if_idx = resolve_route_if_index(route, &cached_gateways);
                            thread::spawn(move || {
                                let _ = add_route(&route_clone, if_idx);
                            });
                        } else {
                            route.status = RouteStatus::Inactive;
                            let target = route.target.clone();
                            let mask = route.mask.clone();
                            let gw = route.gateway.clone();
                            thread::spawn(move || {
                                let _ = delete_route(&target, &mask, Some(&gw));
                            });
                        }
                    }
                }
                let _ = save_config(&guard.config);
            }
            IpcResponse::ok_snapshot(build_snapshot(state))
        }

        IpcCommand::DeleteRoute { id } => {
            {
                let mut guard = state.write();
                if let Some(pos) = guard.config.routes.iter().position(|r| r.id == id) {
                    let route = guard.config.routes.remove(pos);
                    if route.enabled {
                        let target = route.target.clone();
                        let mask = route.mask.clone();
                        let gw = route.gateway.clone();
                        thread::spawn(move || {
                            let _ = delete_route(&target, &mask, Some(&gw));
                        });
                    }
                }
                let _ = save_config(&guard.config);
            }
            IpcResponse::ok_snapshot(build_snapshot(state))
        }
    }
}

/// 若 UI 子进程已存在则将其窗口前置，否则按需启动新的 `--ui` 子进程
fn launch_or_focus_ui(
    state: &Arc<RwLock<SharedState>>,
    ui_child: &Arc<Mutex<Option<Child>>>,
    ipc_port: u16,
    ipc_token: &str,
) {
    // 每次打开主界面时后台自动刷新本机网关并同步动态 IP 变更
    let state_refresh = state.clone();
    thread::spawn(move || {
        let _ = refresh_gateways_and_sync(&state_refresh, false, true, None);
    });

    let mut guard = ui_child.lock();
    if let Some(ref mut child) = *guard {
        match child.try_wait() {
            Ok(None) => {
                // UI 子进程仍在运行，直接将其窗口前置
                let lang = state.read().lang;
                #[cfg(target_os = "windows")]
                {
                    let _ = focus_existing_ui_window(main_window_title(lang));
                }
                return;
            }
            _ => {
                *guard = None;
            }
        }
    }

    if let Ok(exe_path) = std::env::current_exe() {
        if let Ok(child) = Command::new(exe_path)
            .args(["--ui", &ipc_port.to_string(), ipc_token])
            .spawn()
        {
            *guard = Some(child);
        }
    }
}

/// 终止可能正在运行的 UI 子进程（主进程退出时调用）
fn terminate_ui_child(ui_child: &Arc<Mutex<Option<Child>>>) {
    let mut guard = ui_child.lock();
    if let Some(ref mut child) = *guard {
        let _ = child.kill();
        let _ = child.wait();
    }
    *guard = None;
}

/// 构造系统托盘悬停提示文本
fn build_tooltip_text(lang: Language, today_traffic: f64, yesterday_traffic: f64) -> String {
    let today_traffic_str = format_traffic(today_traffic);
    let diff_percent_str = if yesterday_traffic == 0.0 {
        if today_traffic == 0.0 {
            "0%".to_string()
        } else {
            "+100%".to_string()
        }
    } else {
        let diff = (today_traffic - yesterday_traffic) / yesterday_traffic * 100.0;
        if diff > 0.0 {
            format!("+{:.0}%", diff)
        } else if diff < 0.0 {
            format!("{:.0}%", diff)
        } else {
            "0%".to_string()
        }
    };

    match lang {
        Language::Zh => format!(
            "御风 simpleroute 今日流量：{}（{}）",
            today_traffic_str, diff_percent_str
        ),
        Language::En => format!(
            "YF simpleroute Today: {} ({})",
            today_traffic_str, diff_percent_str
        ),
    }
}

/// 默认模式：纯后台守护 + 系统托盘（不加载 OpenGL 与任何字体，极致低内存）
fn run_daemon_process() -> eframe::Result {
    let lang = Language::detect();

    // 单实例互斥保护：若已有守护进程运行，尝试唤起其窗口后安静退出
    #[cfg(target_os = "windows")]
    let _single_instance = match SingleInstanceGuard::acquire() {
        Some(guard) => guard,
        None => {
            let _ = focus_existing_ui_window(main_window_title(lang));
            return Ok(());
        }
    };

    // 启动时先行扫描本机网卡与最新网关
    let initial_gateways = discover_gateways();
    let initial_interfaces = list_network_interfaces(&initial_gateways);

    // 载入持久化配置
    let mut config = load_config();

    // 程序启动时，首先扫描并同步当前电脑上已经手工配置好的静态路由
    let existing_routes = crate::route_manager::scan_existing_routes();
    let mut config_changed = false;
    for (target, mask, gateway) in existing_routes {
        if !config
            .routes
            .iter()
            .any(|r| r.target == target && r.mask == mask && r.gateway == gateway)
        {
            let name = if lang == Language::Zh {
                format!("已同步-{}", target)
            } else {
                format!("Synced-{}", target)
            };
            let matched_gw = initial_gateways
                .iter()
                .find(|g| g.ipv4_gateway.as_deref() == Some(gateway.as_str()));
            let id = format!(
                "{}-{}",
                target.replace('.', "-"),
                chrono::Local::now().timestamp_millis()
            );
            let new_item = RouteItem {
                id,
                name,
                target,
                mask,
                gateway,
                adapter_guid: matched_gw.map(|g| g.adapter_guid.clone()),
                adapter_name: matched_gw.map(|g| g.adapter_short_label(lang)),
                enabled: true,
                status: RouteStatus::Active,
                retry_attempts: 0,
                next_retry_at: None,
                suppress_rebuild_notice: false,
            };
            config.routes.push(new_item);
            config_changed = true;
        }
    }

    // 同步绑定网卡的最新动态网关地址，并兼容迁移老配置
    for route in config.routes.iter_mut() {
        if route.adapter_guid.is_none() {
            if let Some(matched) = initial_gateways
                .iter()
                .find(|g| g.ipv4_gateway.as_deref() == Some(route.gateway.as_str()))
            {
                route.adapter_guid = Some(matched.adapter_guid.clone());
                route.adapter_name = Some(matched.adapter_short_label(lang));
                config_changed = true;
            }
        }
        if let Some(ref guid) = route.adapter_guid {
            if let Some(gw) = initial_gateways.iter().find(|g| &g.adapter_guid == guid) {
                let short_label = gw.adapter_short_label(lang);
                if route.adapter_name.as_deref() != Some(short_label.as_str()) {
                    route.adapter_name = Some(short_label);
                    config_changed = true;
                }
                if let Some(ref latest_v4) = gw.ipv4_gateway {
                    if route.gateway != *latest_v4 {
                        let old_gw = route.gateway.clone();
                        let t = route.target.clone();
                        let m = route.mask.clone();
                        thread::spawn(move || {
                            let _ = delete_route(&t, &m, Some(&old_gw));
                        });
                        route.gateway = latest_v4.clone();
                        config_changed = true;
                    }
                }
            }
        }
    }

    if config_changed {
        let _ = save_config(&config);
    }

    // 启动时若用户指定了默认出口网卡，应用接口跃点数优先级
    if let Some(ref pref_guid) = config.default_gateway_adapter_guid {
        let _ = apply_default_gateway_metric(Some(pref_guid.as_str()), &initial_gateways);
    }
    let initial_active_default = detect_active_default_ipv4_adapter(&initial_gateways);

    // 启动自动恢复所有之前开启的静态路由
    let mut startup_disabled_changed = false;
    for route in config.routes.iter_mut() {
        if route.enabled {
            if !is_route_gateway_available(route, &initial_gateways) {
                route.enabled = false;
                route.status = RouteStatus::Inactive;
                route.reset_retry_state();
                startup_disabled_changed = true;
                continue;
            }
            route.status = RouteStatus::Verifying;
            route.retry_attempts = 1;
            route.next_retry_at = Some(Instant::now() + ROUTE_RETRY_INTERVAL);
            let r_clone = route.clone();
            let if_idx = resolve_route_if_index(route, &initial_gateways);
            thread::spawn(move || {
                let _ = add_route(&r_clone, if_idx);
            });
        } else {
            route.status = RouteStatus::Inactive;
            route.reset_retry_state();
        }
    }
    if startup_disabled_changed {
        let _ = save_config(&config);
    }

    let shared_state = Arc::new(RwLock::new(SharedState {
        config,
        current_rx_speed: 0.0,
        current_tx_speed: 0.0,
        gateways: initial_gateways,
        active_default_adapter_guid: initial_active_default,
        interfaces: initial_interfaces,
        lang,
    }));

    // ==================== 1. 本地 IPC 服务端（仅 127.0.0.1 随机端口） ====================
    let listener = TcpListener::bind("127.0.0.1:0").expect("无法绑定本地 IPC 端口");
    let ipc_port = listener.local_addr().unwrap().port();
    let ipc_token = generate_session_token();
    let ui_child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));

    {
        let state_ipc = shared_state.clone();
        let expected_token = ipc_token.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let state_req = state_ipc.clone();
                let token_req = expected_token.clone();
                thread::spawn(move || {
                    let mut stream = stream;
                    match read_request(&stream) {
                        Ok(req) => {
                            if req.token != token_req {
                                write_response(&mut stream, &IpcResponse::err("鉴权失败"));
                                return;
                            }
                            let resp = handle_ipc_command(&state_req, req.command);
                            write_response(&mut stream, &resp);
                        }
                        Err(e) => {
                            write_response(&mut stream, &IpcResponse::err(e));
                        }
                    }
                });
            }
        });
    }

    // ==================== 2. 主线程初始化 COM 并创建系统托盘与右键菜单 ====================
    #[cfg(target_os = "windows")]
    unsafe {
        #[link(name = "ole32")]
        unsafe extern "system" {
            fn CoInitializeEx(pv_reserved: *const std::ffi::c_void, dw_co_init: u32) -> i32;
        }
        // COINIT_APARTMENTTHREADED = 0x2（原 eframe/winit 会隐式初始化 COM，纯托盘模式需显式初始化）
        let _ = CoInitializeEx(std::ptr::null(), 0x2);
    }

    let mut tray_opt = None;
    for attempt in 0..5 {
        let tray_icon = create_default_icon();
        let tray_menu = Menu::new();
        let show_item =
            MenuItem::with_id("show", lang.t("显示主界面", "Open UI Panel"), true, None);
        let recheck_item = MenuItem::with_id(
            "recheck",
            lang.t("重新检测网络", "Redetect Network"),
            true,
            None,
        );
        let exit_item = MenuItem::with_id("exit", lang.t("退出", "Exit"), true, None);

        let _ = tray_menu.append(&show_item);
        let _ = tray_menu.append(&recheck_item);
        let _ = tray_menu.append(&exit_item);

        match TrayIconBuilder::new()
            .with_menu(Box::new(tray_menu))
            .with_tooltip(lang.t("Simpleroute 静态路由托盘管理器", "Simpleroute Tray Manager"))
            .with_icon(tray_icon)
            .build()
        {
            Ok(t) => {
                tray_opt = Some(t);
                break;
            }
            Err(_) if attempt < 4 => {
                // 开机自启时 Explorer 任务栏可能尚未就绪，短暂等待后重试
                thread::sleep(Duration::from_millis(500));
            }
            Err(e) => panic!("创建系统托盘失败: {:?}", e),
        }
    }
    let tray = tray_opt.unwrap();

    // 托盘菜单事件接收线程
    {
        let state_menu = shared_state.clone();
        let child_menu = ui_child.clone();
        let token_menu = ipc_token.clone();
        thread::spawn(move || {
            while let Ok(event) = tray_icon::menu::MenuEvent::receiver().recv() {
                if event.id == "show" {
                    launch_or_focus_ui(&state_menu, &child_menu, ipc_port, &token_menu);
                } else if event.id == "exit" {
                    terminate_ui_child(&child_menu);
                    {
                        let state = state_menu.read();
                        let _ = save_config(&state.config);
                    }
                    std::process::exit(0);
                } else if event.id == "recheck" {
                    {
                        let mut state = state_menu.write();
                        for r in state.config.routes.iter_mut() {
                            if r.enabled {
                                r.status = RouteStatus::Verifying;
                                r.reset_retry_state();
                            }
                        }
                    }
                    let state_refresh = state_menu.clone();
                    thread::spawn(move || {
                        let _ = refresh_gateways_and_sync(&state_refresh, true, true, None);
                    });
                }
            }
        });
    }

    // 托盘双击事件接收线程
    {
        let state_click = shared_state.clone();
        let child_click = ui_child.clone();
        let token_click = ipc_token.clone();
        thread::spawn(move || {
            while let Ok(event) = tray_icon::TrayIconEvent::receiver().recv() {
                if let tray_icon::TrayIconEvent::DoubleClick { .. } = event {
                    launch_or_focus_ui(&state_click, &child_click, ipc_port, &token_click);
                }
            }
        });
    }

    // ==================== 3. 后台流量监控与路由健康自动修复线程 ====================
    {
        let state_for_monitor = shared_state.clone();
        thread::spawn(move || {
            let (init_selected, init_luids, init_today_mb) = {
                let state = state_for_monitor.read();
                let luids: Vec<u64> = state.gateways.iter().map(|g| g.luid).collect();
                (
                    state.config.selected_interface_name.clone(),
                    luids,
                    state.config.today_traffic_mb,
                )
            };
            let mut calculator = SpeedCalculator::new(init_selected, &init_luids);
            let mut last_alarm_time: Option<Instant> = None;

            // 注册 Windows 内核网络接口/地址/路由变化监听，实现事件驱动 + 防抖同步
            let network_watcher = NetworkChangeWatcher::start();
            let fallback_poll_interval = if network_watcher.has_network_watcher() {
                Duration::from_secs(30)
            } else {
                Duration::from_secs(3)
            };
            let mut last_gateway_scan = Instant::now();
            let mut pending_network_sync_at: Option<Instant> = None;

            let lang = state_for_monitor.read().lang;
            let mut is_first_check = true;
            let mut tick_count: u64 = 0;
            let mut last_saved_at = Instant::now();
            let mut last_saved_today_mb = init_today_mb;

            loop {
                let now = Instant::now();
                let mut config_save_needed = false;

                // 1. 消费内核网络变化事件并执行 500ms 防抖合并（将 WiFi 连接瞬间的多次事件合并为一次）
                let net_dirty = network_watcher.take_network_dirty();
                let route_dirty = network_watcher.take_route_dirty();
                if net_dirty || route_dirty {
                    pending_network_sync_at = Some(now + Duration::from_millis(500));
                }

                let should_check_gateways = pending_network_sync_at.is_some_and(|t| now >= t)
                    || now.duration_since(last_gateway_scan) >= fallback_poll_interval;

                if should_check_gateways {
                    pending_network_sync_at = None;
                    last_gateway_scan = now;
                    let latest_gateways = discover_gateways();
                    let latest_default = detect_active_default_ipv4_adapter(&latest_gateways);
                    let need_sync = {
                        let state = state_for_monitor.read();
                        let gateways_changed = state.gateways != latest_gateways;
                        let default_drifted =
                            match state.config.default_gateway_adapter_guid.as_deref() {
                                Some(pref) => {
                                    latest_default.as_deref() != Some(pref)
                                        && latest_gateways
                                            .iter()
                                            .any(|g| g.adapter_guid == pref && g.has_ipv4())
                                }
                                None => state.active_default_adapter_guid != latest_default,
                            };
                        gateways_changed || default_drifted
                    };

                    if need_sync {
                        // 直接复用已扫描结果，避免重复调用 GetAdaptersAddresses
                        let _ = refresh_gateways_and_sync(
                            &state_for_monitor,
                            true,
                            true,
                            Some((latest_gateways, latest_default)),
                        );
                    }
                }

                // 2. 每 1 秒（每 2 个 500ms tick）执行一次流量采样、超限报警与批量路由自检
                let is_second_tick = tick_count.is_multiple_of(2);
                tick_count = tick_count.wrapping_add(1);

                if is_second_tick {
                    let (alarm_enabled, alarm_limit, selected_name, gateway_luids) = {
                        let state = state_for_monitor.read();
                        let luids: Vec<u64> = state.gateways.iter().map(|g| g.luid).collect();
                        (
                            state.config.enable_alarm,
                            state.config.alarm_limit_mb,
                            state.config.selected_interface_name.clone(),
                            luids,
                        )
                    };

                    let (rx_speed, tx_speed) = calculator.update(selected_name, &gateway_luids);

                    {
                        let mut state = state_for_monitor.write();
                        state.current_rx_speed = rx_speed;
                        state.current_tx_speed = tx_speed;

                        let current_date = chrono::Local::now().format("%Y-%m-%d").to_string();
                        if state.config.last_traffic_date.is_empty() {
                            state.config.last_traffic_date = current_date;
                            config_save_needed = true;
                        } else if state.config.last_traffic_date != current_date {
                            state.config.yesterday_traffic_mb = state.config.today_traffic_mb;
                            state.config.today_traffic_mb = 0.0;
                            state.config.last_traffic_date = current_date;
                            config_save_needed = true;
                        }

                        let current_second_traffic_mb = rx_speed + tx_speed;
                        state.config.today_traffic_mb += current_second_traffic_mb;
                    }

                    // 流量超限报警校验 (1 MB/s = 8 Mbps)
                    let rx_speed_mbps = rx_speed * 8.0;
                    if alarm_enabled && alarm_limit > 0.0 && rx_speed_mbps > alarm_limit {
                        let should_alarm = match last_alarm_time {
                            None => true,
                            Some(last) => now.duration_since(last) > Duration::from_secs(30),
                        };

                        if should_alarm {
                            last_alarm_time = Some(now);
                            let summary =
                                lang.t("⚠️ Simpleroute 流量报警", "⚠️ Simpleroute Traffic Alarm");
                            let body = if lang == Language::Zh {
                                format!(
                                    "当前网卡下载速率 {:.2} Mbps 已超出您的限值设定 ({:.2} Mbps)！",
                                    rx_speed_mbps, alarm_limit
                                )
                            } else {
                                format!(
                                    "Current download rate {:.2} Mbps has exceeded your limit setting ({:.2} Mbps)!",
                                    rx_speed_mbps, alarm_limit
                                )
                            };
                            show_notification(summary, &body, 5000);
                        }
                    }

                    // 路由运行状态自检与掉线自动恢复（单次抓取内核路由表快照供所有启用路由复用）
                    let has_enabled_routes = {
                        let state = state_for_monitor.read();
                        state.config.routes.iter().any(|r| r.enabled)
                    };
                    let route_table_snapshot = if has_enabled_routes {
                        Some(RouteTableSnapshot::capture())
                    } else {
                        None
                    };

                    {
                        let mut state = state_for_monitor.write();
                        let mut changed = false;
                        let mut give_up_notices: Vec<String> = Vec::new();
                        let mut routes_to_reapply: Vec<(RouteItem, Option<u32>)> = Vec::new();
                        let cached_gateways = state.gateways.clone();

                        for route in state.config.routes.iter_mut() {
                            if !route.enabled {
                                if route.status != RouteStatus::Inactive
                                    && !matches!(route.status, RouteStatus::Failed(_))
                                {
                                    route.status = RouteStatus::Inactive;
                                    changed = true;
                                }
                                route.reset_retry_state();
                                continue;
                            }

                            let is_active_in_os =
                                route_table_snapshot.as_ref().is_some_and(|snap| {
                                    snap.contains(&route.target, &route.mask, &route.gateway)
                                });

                            match route.status {
                                RouteStatus::Active => {
                                    if !is_active_in_os {
                                        route.status = RouteStatus::Verifying;
                                        route.retry_attempts = 1;
                                        route.next_retry_at = Some(now + ROUTE_RETRY_INTERVAL);
                                        route.suppress_rebuild_notice = false;
                                        changed = true;
                                        let if_idx =
                                            resolve_route_if_index(route, &cached_gateways);
                                        routes_to_reapply.push((route.clone(), if_idx));
                                    }
                                }
                                RouteStatus::Verifying | RouteStatus::Inactive => {
                                    if is_active_in_os {
                                        let prev_status = route.status.clone();
                                        let suppress_notice = route.suppress_rebuild_notice;
                                        route.status = RouteStatus::Active;
                                        route.reset_retry_state();
                                        changed = true;

                                        if !is_first_check
                                            && prev_status != RouteStatus::Inactive
                                            && !suppress_notice
                                        {
                                            let r_name = route.name.clone();
                                            let summary = lang.t(
                                                "🔄 Simpleroute 路由已重建",
                                                "🔄 Simpleroute Route Rebuilt",
                                            );
                                            let body = if lang == Language::Zh {
                                                format!(
                                                    "静态路由 [{}] 意外丢失后已自动重建并生效！",
                                                    r_name
                                                )
                                            } else {
                                                format!(
                                                    "Static route [{}] was lost and has been rebuilt automatically!",
                                                    r_name
                                                )
                                            };
                                            show_notification(summary, &body, 4000);
                                        }
                                    } else if route.retry_attempts == 0 {
                                        route.status = RouteStatus::Verifying;
                                        route.retry_attempts = 1;
                                        route.next_retry_at = Some(now + ROUTE_RETRY_INTERVAL);
                                        changed = true;
                                        let if_idx =
                                            resolve_route_if_index(route, &cached_gateways);
                                        routes_to_reapply.push((route.clone(), if_idx));
                                    } else if route.next_retry_at.is_none_or(|t| now >= t) {
                                        if route.retry_attempts >= ROUTE_MAX_ATTEMPTS {
                                            route.status = RouteStatus::Failed(
                                                if lang == Language::Zh {
                                                    format!(
                                                        "已自动重试 {} 次仍无法恢复，已停止自动重试并关闭开关",
                                                        ROUTE_MAX_ATTEMPTS
                                                    )
                                                } else {
                                                    format!(
                                                        "Still down after {} automatic retries; automatic recovery stopped and the switch was turned off",
                                                        ROUTE_MAX_ATTEMPTS
                                                    )
                                                },
                                            );
                                            route.next_retry_at = None;
                                            route.enabled = false;
                                            changed = true;
                                            give_up_notices.push(route.name.clone());
                                        } else {
                                            route.retry_attempts += 1;
                                            route.next_retry_at = Some(now + ROUTE_RETRY_INTERVAL);
                                            changed = true;
                                            let if_idx =
                                                resolve_route_if_index(route, &cached_gateways);
                                            routes_to_reapply.push((route.clone(), if_idx));
                                        }
                                    }
                                }
                                RouteStatus::Failed(_) => {}
                            }
                        }

                        if changed {
                            config_save_needed = true;
                        }

                        if !routes_to_reapply.is_empty() {
                            thread::spawn(move || {
                                for (r, if_idx) in routes_to_reapply {
                                    let _ = add_route(&r, if_idx);
                                }
                            });
                        }

                        if !give_up_notices.is_empty() {
                            let summary = lang.t(
                                "⚠️ Simpleroute 路由恢复失败",
                                "⚠️ Simpleroute Route Recovery Failed",
                            );
                            for r_name in give_up_notices {
                                let body = if lang == Language::Zh {
                                    format!(
                                        "静态路由 [{}] 掉线后自动重试 {} 次均未恢复，已停止自动重试并关闭开关；可在面板中手动重新开启。",
                                        r_name, ROUTE_MAX_ATTEMPTS
                                    )
                                } else {
                                    format!(
                                        "Static route [{}] is still down after {} automatic retries; automatic recovery stopped and the switch was turned off. Re-enable it in the panel to try again.",
                                        r_name, ROUTE_MAX_ATTEMPTS
                                    )
                                };
                                show_notification(summary, &body, 6000);
                            }
                        }
                    }

                    is_first_check = false;

                    // 配置变更立即落盘；纯流量统计每 60 秒且变化 >= 0.1 MB 才落盘，降低空闲磁盘写入
                    let current_today_mb = state_for_monitor.read().config.today_traffic_mb;
                    let traffic_flush_due = now.duration_since(last_saved_at)
                        >= Duration::from_secs(60)
                        && (current_today_mb - last_saved_today_mb).abs() >= 0.1;

                    if config_save_needed || traffic_flush_due {
                        last_saved_at = now;
                        last_saved_today_mb = current_today_mb;
                        let state = state_for_monitor.read();
                        let _ = save_config(&state.config);
                    }
                }

                thread::sleep(Duration::from_millis(500));
            }
        });
    }

    // ==================== 4. 主线程运行原生 Win32 消息循环（承载系统托盘） ====================
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, GetMessageW, MSG, SetTimer, TranslateMessage, WM_TIMER,
        };

        // 启动初始化完成后修剪一次冷内存页，进一步压低后台常驻工作集
        trim_process_working_set();

        let mut last_tooltip = String::new();
        unsafe {
            // 每 2 秒触发一次 WM_TIMER，在主线程内安全更新托盘 Tooltip（阻塞式等待，0% CPU）
            SetTimer(0, 0, 2000, None);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                if msg.message == WM_TIMER {
                    let (today, yesterday) = {
                        let state = shared_state.read();
                        (
                            state.config.today_traffic_mb,
                            state.config.yesterday_traffic_mb,
                        )
                    };
                    let tooltip = build_tooltip_text(lang, today, yesterday);
                    if tooltip != last_tooltip {
                        let _ = tray.set_tooltip(Some(&tooltip));
                        last_tooltip = tooltip;
                    }
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    drop(tray);
    Ok(())
}

/// UI 子进程模式（`simpleroute.exe --ui <port> <token>`）：按需创建窗口，关闭即彻底退出释放全部内存
fn run_ui_process(port: u16, token: String) -> eframe::Result {
    let ipc_client = IpcClient::new(port, token);

    // 启动前先向守护进程拉取初始快照；若守护进程不可达则直接退出
    let initial_snapshot = match ipc_client.call(IpcCommand::GetSnapshot) {
        Ok(resp) if resp.ok => match resp.snapshot {
            Some(snap) => snap,
            None => return Ok(()),
        },
        _ => return Ok(()),
    };

    let lang = initial_snapshot.lang;
    let shared_state = Arc::new(RwLock::new(SharedState {
        config: initial_snapshot.config,
        current_rx_speed: initial_snapshot.current_rx_speed,
        current_tx_speed: initial_snapshot.current_tx_speed,
        gateways: initial_snapshot.gateways,
        active_default_adapter_guid: initial_snapshot.active_default_adapter_guid,
        interfaces: initial_snapshot.interfaces,
        lang,
    }));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(main_window_title(lang))
            .with_inner_size([480.0, 660.0])
            .with_resizable(false)
            .with_maximize_button(false)
            .with_taskbar(false)
            .with_decorations(false)
            .with_icon(load_window_icon())
            .with_visible(true),
        ..Default::default()
    };

    let state_app = shared_state.clone();
    let client_app = ipc_client.clone();

    eframe::run_native(
        "Simpleroute",
        options,
        Box::new(move |cc| {
            let egui_ctx = cc.egui_ctx.clone();
            crate::gui::setup_chinese_font(&egui_ctx);

            // 后台定期从守护进程拉取最新实时网速与路由状态
            let state_poll = state_app.clone();
            let client_poll = client_app.clone();
            let ctx_poll = egui_ctx.clone();
            thread::spawn(move || {
                let mut consecutive_failures = 0u32;
                let mut tick = 0u32;
                loop {
                    thread::sleep(Duration::from_millis(500));
                    tick = tick.saturating_add(1);
                    // 首帧与 OpenGL 上下文初始化稳定约 1.5s 后执行一次工作集修剪，回收驱动初始化冷页
                    #[cfg(target_os = "windows")]
                    if tick == 3 {
                        trim_process_working_set();
                    }
                    match client_poll.call(IpcCommand::GetSnapshot) {
                        Ok(resp) if resp.ok => {
                            consecutive_failures = 0;
                            if let Some(snap) = resp.snapshot {
                                {
                                    let mut guard = state_poll.write();
                                    guard.config = snap.config;
                                    guard.current_rx_speed = snap.current_rx_speed;
                                    guard.current_tx_speed = snap.current_tx_speed;
                                    guard.gateways = snap.gateways;
                                    guard.active_default_adapter_guid =
                                        snap.active_default_adapter_guid;
                                    guard.interfaces = snap.interfaces;
                                    guard.lang = snap.lang;
                                }
                                ctx_poll.request_repaint();
                            }
                        }
                        _ => {
                            consecutive_failures += 1;
                            // 守护进程已退出或失联，自动结束 UI 子进程，防止僵尸窗口
                            if consecutive_failures >= 3 {
                                std::process::exit(0);
                            }
                        }
                    }
                }
            });

            Ok(Box::new(SimplerouteApp::new(state_app, client_app)))
        }),
    )
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 4 && args[1] == "--ui" {
        if let Ok(port) = args[2].parse::<u16>() {
            return run_ui_process(port, args[3].clone());
        }
        return Ok(());
    }
    run_daemon_process()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_gateway(guid: &str, name: &str, v4: Option<&str>) -> GatewayOption {
        GatewayOption {
            adapter_guid: guid.to_string(),
            friendly_name: name.to_string(),
            if_type: 71,
            ipv4_if_index: 12,
            ipv6_if_index: 12,
            luid: 123,
            ipv4_gateway: v4.map(str::to_string),
            ipv6_gateway: None,
        }
    }

    fn sample_route(guid: Option<&str>, gw: &str) -> RouteItem {
        RouteItem {
            id: "r1".to_string(),
            name: "路由-104.194.72.178".to_string(),
            target: "104.194.72.178".to_string(),
            mask: "255.255.255.255".to_string(),
            gateway: gw.to_string(),
            adapter_guid: guid.map(str::to_string),
            adapter_name: Some("无线局域网适配器 WLAN".to_string()),
            enabled: false,
            status: RouteStatus::Inactive,
            retry_attempts: 0,
            next_retry_at: None,
            suppress_rebuild_notice: false,
        }
    }

    #[test]
    fn test_match_changed_gateway_for_route_by_guid_and_ip() {
        let wlan = sample_gateway("{GUID-WLAN}", "WLAN", Some("10.172.229.43"));
        let eth = sample_gateway("{GUID-ETH}", "以太网", Some("192.168.100.1"));

        // 按绑定 GUID 精确匹配新上线网卡
        let route_by_guid = sample_route(Some("{GUID-WLAN}"), "10.172.229.43");
        assert_eq!(
            match_changed_gateway_for_route(&route_by_guid, &[&wlan]),
            Some(&wlan)
        );
        // 仅无关网卡变化时不误匹配
        assert_eq!(
            match_changed_gateway_for_route(&route_by_guid, &[&eth]),
            None
        );

        // 老配置未绑定 GUID 时，按网关 IP 匹配
        let legacy_route = sample_route(None, "10.172.229.43");
        assert_eq!(
            match_changed_gateway_for_route(&legacy_route, &[&wlan]),
            Some(&wlan)
        );
        assert_eq!(
            match_changed_gateway_for_route(&legacy_route, &[&eth]),
            None
        );
    }

    #[test]
    fn test_format_auto_activated_body() {
        let single = vec![(
            "路由-104.194.72.178".to_string(),
            "104.194.72.178/32".to_string(),
            "10.172.229.43".to_string(),
        )];
        let zh = format_auto_activated_body(&single, Language::Zh);
        assert!(zh.contains("路由-104.194.72.178"));
        assert!(zh.contains("104.194.72.178/32 -> 10.172.229.43"));

        let en = format_auto_activated_body(&single, Language::En);
        assert!(en.contains("auto-activated static route"));
    }
}
