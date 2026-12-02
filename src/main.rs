#![windows_subsystem = "windows"]

mod config;
mod gateway;
mod gui;
mod locale;
mod route_manager;
mod traffic;

use parking_lot::RwLock;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use tray_icon::menu::{Menu, MenuItem};
use tray_icon::{Icon, TrayIconBuilder};

use crate::config::{
    ROUTE_MAX_ATTEMPTS, ROUTE_RETRY_INTERVAL, RouteItem, RouteStatus, load_config, save_config,
};
use crate::gateway::{
    GatewayOption, apply_default_gateway_metric, detect_active_default_ipv4_adapter,
    discover_gateways,
};
use crate::gui::{SharedState, SimplerouteApp};
use crate::route_manager::{add_route, check_route_active, delete_route};
use crate::traffic::{SpeedCalculator, list_network_interfaces};

/// 动态在内存中生成一个 16x16 的渐变彩色圆角 RGBA 像素矩阵作为系统托盘图标，
/// 完全摆脱外部图片文件的依赖，保障打包和运行的绝对稳定。
fn create_default_icon() -> Icon {
    let png_bytes = include_bytes!("img/logo32.png");
    let decoder = png::Decoder::new(&png_bytes[..]);
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).unwrap();
    let rgba = buf[..info.buffer_size()].to_vec();
    Icon::from_rgba(rgba, info.width, info.height).unwrap()
}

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

/// 全局存储主窗口的 Win32 HWND 句柄，供后台线程直接通过 OS 原生 API 操控窗口显隐
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

/// 移出屏幕时使用的坐标（远小于任何显示器边界，同时保证窗口仍为 WS_VISIBLE）
const OFFSCREEN_POS: i32 = -20000;
/// “隐藏”前窗口所在位置，恢复时原位还原
static SAVED_WINDOW_X: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static SAVED_WINDOW_Y: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// 通过 Win32 FindWindowW 搜索主窗口句柄并缓存到全局静态变量
#[cfg(target_os = "windows")]
fn find_and_cache_hwnd(title: &str) {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = std::ffi::OsStr::new(title)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let hwnd = windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW(
            std::ptr::null(),
            wide.as_ptr(),
        );
        if hwnd != 0 {
            MAIN_HWND.store(hwnd, Ordering::Relaxed);
        }
    }
}

/// 通过 Win32 原生 API 直接强行拉起并前置主窗口（完全绕过 eframe/egui 内部管道）
fn win32_show_window() {
    let hwnd = MAIN_HWND.load(Ordering::Relaxed);
    if hwnd != 0 {
        unsafe {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                SW_SHOW, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow,
                SetWindowPos, ShowWindow,
            };
            // 先回到“隐藏”前的位置（首次显示时落在屏幕左上区域偏移一点的位置）
            let mut x = SAVED_WINDOW_X.load(Ordering::Relaxed);
            let mut y = SAVED_WINDOW_Y.load(Ordering::Relaxed);
            if x <= OFFSCREEN_POS + 1 || y <= OFFSCREEN_POS + 1 || (x == 0 && y == 0) {
                x = 120;
                y = 120;
            }
            SetWindowPos(
                hwnd,
                0,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
        }
    }
}

/// 把主窗口移出所有显示器来“隐藏”，而**不**清除 WS_VISIBLE 标志。
///
/// 关键原因：Windows 不会给隐藏（WS_VISIBLE 为假）的窗口送 WM_PAINT，
/// 而 eframe 0.29 在“重绘到期 + request_redraw 没反应”的情况下会把 winit
/// 事件循环的 ControlFlow 永久留在 Poll 上，结果是后台常驻时 100% 占满一个 CPU 核
/// （实测：隐藏窗口 + 待处理重绘 → 事件循环空转，CPU 从 0.2% 升到 100%）。
/// 因此隐藏改为“移到屏幕外但保持可见”，并将重绘请求全部停掉（见 window_visible 标志）。
fn win32_hide_window() {
    let hwnd = MAIN_HWND.load(Ordering::Relaxed);
    if hwnd == 0 {
        return;
    }
    unsafe {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowRect, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
        };
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetWindowRect(hwnd, &mut rect) != 0 && rect.left > OFFSCREEN_POS + 1 {
            SAVED_WINDOW_X.store(rect.left, Ordering::Relaxed);
            SAVED_WINDOW_Y.store(rect.top, Ordering::Relaxed);
        }
        SetWindowPos(
            hwnd,
            0,
            OFFSCREEN_POS,
            OFFSCREEN_POS,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// 一次网关刷新与路由同步的结果摘要
#[derive(Debug, Default)]
pub struct GatewayRefreshSummary {
    pub gateway_count: usize,
    pub updated_route_names: Vec<String>,
    pub default_metric_error: Option<String>,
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

/// 刷新本机网关与网卡列表，并将动态变化同步到所有绑定网卡的路由与默认出口
pub fn refresh_gateways_and_sync(
    state: &Arc<RwLock<SharedState>>,
    force_apply_default_metric: bool,
) -> GatewayRefreshSummary {
    let gateways = discover_gateways();
    let interfaces = list_network_interfaces(&gateways);
    let mut active_default = detect_active_default_ipv4_adapter(&gateways);

    let mut routes_to_rebuild: Vec<(String, String, String, RouteItem, Option<u32>)> = Vec::new();
    let mut updated_route_names: Vec<String> = Vec::new();
    let preferred_default_guid: Option<String>;
    let mut should_apply_metric = false;

    {
        let mut guard = state.write();
        let lang = guard.lang;
        let now = Instant::now();
        let mut config_changed = false;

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

    // 在锁外执行动态网关变更导致的路由删除与重建
    for (target, mask, old_gw, new_route, if_idx) in routes_to_rebuild {
        thread::spawn(move || {
            let _ = delete_route(&target, &mask, Some(&old_gw));
            let _ = add_route(&new_route, if_idx);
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

    GatewayRefreshSummary {
        gateway_count: gateways.len(),
        updated_route_names,
        default_metric_error,
    }
}

fn main() -> eframe::Result {
    // 自动检测系统 UI 语言
    let lang = crate::locale::Language::detect();

    // 启动时先行扫描本机网卡与最新网关
    let initial_gateways = discover_gateways();
    let initial_interfaces = list_network_interfaces(&initial_gateways);

    // 载入持久化配置
    let mut config = load_config();

    // 程序启动时，首先扫描并同步当前电脑上已经手工配置好的静态路由
    let existing_routes = crate::route_manager::scan_existing_routes();
    let mut config_changed = false;
    for (target, mask, gateway) in existing_routes {
        // 如果在当前配置的路由中，没有找到相同目标、掩码和网关的项：
        if !config
            .routes
            .iter()
            .any(|r| r.target == target && r.mask == mask && r.gateway == gateway)
        {
            let name = if lang == crate::locale::Language::Zh {
                format!("已同步-{}", target)
            } else {
                format!("Synced-{}", target)
            };
            let matched_gw = initial_gateways
                .iter()
                .find(|g| g.ipv4_gateway.as_deref() == Some(gateway.as_str()));
            // 毫秒级时间戳确保 ID 唯一性
            let id = format!(
                "{}-{}",
                target.replace(".", "-"),
                chrono::Local::now().timestamp_millis()
            );
            let new_item = crate::config::RouteItem {
                id,
                name,
                target,
                mask,
                gateway,
                adapter_guid: matched_gw.map(|g| g.adapter_guid.clone()),
                adapter_name: matched_gw.map(|g| g.adapter_short_label(lang)),
                enabled: true,               // 已存在的静态路由，默认设为启用状态
                status: RouteStatus::Active, // 已经在路由表，直接标记为生效
                retry_attempts: 0,
                next_retry_at: None,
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

    // 程序启动时，自动尝试重新添加所有之前开启的静态路由，实现“断线/重启自动恢复”
    // 若配置的网关在当前系统中不存在，则保持不可开启（关闭）状态，避免无效重试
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
            // 启动时立即下发第 1 次，之后按 10 分钟节奏重试
            route.retry_attempts = 1;
            route.next_retry_at = Some(Instant::now() + ROUTE_RETRY_INTERVAL);
            let r_clone = route.clone();
            let if_idx = resolve_route_if_index(route, &initial_gateways);
            // 在独立线程运行，防止阻塞主初始化流程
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

    // 初始化全局共享状态
    let show_window_requested = Arc::new(AtomicBool::new(false));
    let exit_requested = Arc::new(AtomicBool::new(false));
    // 主窗口可见性标志：启动时静默隐藏，因此初始为 false
    let window_visible = Arc::new(AtomicBool::new(false));

    let shared_state = Arc::new(RwLock::new(SharedState {
        config,
        current_rx_speed: 0.0,
        current_tx_speed: 0.0,
        gateways: initial_gateways,
        active_default_adapter_guid: initial_active_default,
        interfaces: initial_interfaces,
        show_window_requested: show_window_requested.clone(),
        exit_requested: exit_requested.clone(),
        window_visible: window_visible.clone(),
        lang,
    }));

    // 运行 eframe / egui 视口
    //
    // 注意：这里**不能**再用 with_visible(false)。窗口一旦真正隐藏，Windows 就不再送
    // WM_PAINT，eframe 会把事件循环卡在 ControlFlow::Poll 上 100% 空转一个核。
    // 静默启动改为：窗口保持可见，但创建在屏幕外（+ 不出现在任务栏/Alt-Tab）。
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(lang.t(
                "Simpleroute 静态路由托盘管理器",
                "Simpleroute Route Manager",
            ))
            .with_inner_size([480.0, 660.0])
            .with_resizable(false)
            .with_maximize_button(false)
            .with_taskbar(false) // 纯托盘应用：不出现在任务栏与 Alt-Tab
            .with_decorations(false) // 隐藏 Windows 默认窗口头部边框
            .with_icon(load_window_icon())
            .with_position([OFFSCREEN_POS as f32, OFFSCREEN_POS as f32])
            .with_visible(true), // 屏幕外可见，启动时对用户无感
        ..Default::default()
    };

    let state_app = shared_state.clone();

    eframe::run_native(
        "Simpleroute",
        options,
        Box::new(move |cc| {
            let egui_ctx = cc.egui_ctx.clone();

            // 解决 egui 默认英文字体渲染中文产生的方框乱码，载入系统自带中文字体
            crate::gui::setup_chinese_font(&egui_ctx);

            // ==================== 1. 主线程托管系统托盘与菜单 ====================
            let lang = {
                let state = state_app.read();
                state.lang
            };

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

            // 在主线程内创建系统托盘，它的隐藏窗口将自动归属于主线程的消息循环
            let tray = TrayIconBuilder::new()
                .with_menu(Box::new(tray_menu))
                .with_tooltip(lang.t("Simpleroute 静态路由托盘管理器", "Simpleroute Tray Manager"))
                .with_icon(tray_icon)
                .build()
                .unwrap();

            // 缓存主窗口的 Win32 HWND 句柄（此时窗口已由 eframe 创建完毕）
            #[cfg(target_os = "windows")]
            {
                let window_title = lang.t(
                    "Simpleroute 静态路由托盘管理器",
                    "Simpleroute Route Manager",
                );
                find_and_cache_hwnd(window_title);
            }

            // 启动专属的后台托盘菜单事件接收线程（阻塞式读取，对 CPU 极其友好）
            let ctx_clone = egui_ctx.clone();
            let state_clone = state_app.clone();
            thread::spawn(move || {
                while let Ok(event) = tray_icon::menu::MenuEvent::receiver().recv() {
                    if event.id == "show" {
                        // 防御性地重新查找并缓存一次主窗口 HWND，确保启动隐藏状态下也能 100% 成功拉起
                        #[cfg(target_os = "windows")]
                        {
                            let state = state_clone.read();
                            let window_title = state.lang.t(
                                "Simpleroute 静态路由托盘管理器",
                                "Simpleroute Route Manager",
                            );
                            find_and_cache_hwnd(window_title);
                        }

                        // 通过 Win32 原生 API 直接拉起窗口（完全绕过 eframe 隐藏时的内部停滞）
                        #[cfg(target_os = "windows")]
                        win32_show_window();
                        // 每次打开主界面时自动刷新本机网关并同步动态 IP 变更
                        let state_refresh = state_clone.clone();
                        let ctx_refresh = ctx_clone.clone();
                        thread::spawn(move || {
                            let _ = refresh_gateways_and_sync(&state_refresh, false);
                            ctx_refresh.request_repaint();
                        });
                        // 同步 eframe 内部状态并请求重绘
                        state_clone
                            .read()
                            .window_visible
                            .store(true, Ordering::Relaxed);
                        ctx_clone.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        ctx_clone.send_viewport_cmd(egui::ViewportCommand::Focus);
                        ctx_clone.request_repaint();
                    } else if event.id == "exit" {
                        // 先保存配置防止数据丢失，然后强行退出进程
                        {
                            let state = state_clone.read();
                            let _ = save_config(&state.config);
                        }
                        std::process::exit(0);
                    } else if event.id == "recheck" {
                        {
                            let mut state = state_clone.write();
                            for r in state.config.routes.iter_mut() {
                                if r.enabled {
                                    // 手动重新检测 = 重新开始一轮自动恢复（清空重试计数）
                                    r.status = RouteStatus::Verifying;
                                    r.reset_retry_state();
                                }
                            }
                        }
                        let state_refresh = state_clone.clone();
                        let ctx_refresh = ctx_clone.clone();
                        thread::spawn(move || {
                            let _ = refresh_gateways_and_sync(&state_refresh, true);
                            ctx_refresh.request_repaint();
                        });
                        ctx_clone.request_repaint();
                    }
                }
            });

            // 启动专属的后台托盘双击事件接收线程
            let ctx_clone2 = egui_ctx.clone();
            let state_clone2 = state_app.clone();
            thread::spawn(move || {
                while let Ok(event) = tray_icon::TrayIconEvent::receiver().recv() {
                    match event {
                        tray_icon::TrayIconEvent::DoubleClick { .. } => {
                            // 防御性地重新查找并缓存一次主窗口 HWND，确保启动隐藏状态下也能 100% 成功拉起
                            #[cfg(target_os = "windows")]
                            {
                                let state = state_clone2.read();
                                let window_title = state.lang.t(
                                    "Simpleroute 静态路由托盘管理器",
                                    "Simpleroute Route Manager",
                                );
                                find_and_cache_hwnd(window_title);
                            }

                            // 通过 Win32 原生 API 直接拉起窗口
                            #[cfg(target_os = "windows")]
                            win32_show_window();
                            // 每次双击打开主界面时自动刷新本机网关并同步动态 IP 变更
                            let state_refresh = state_clone2.clone();
                            let ctx_refresh = ctx_clone2.clone();
                            thread::spawn(move || {
                                let _ = refresh_gateways_and_sync(&state_refresh, false);
                                ctx_refresh.request_repaint();
                            });
                            state_clone2
                                .read()
                                .window_visible
                                .store(true, Ordering::Relaxed);
                            ctx_clone2.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                            ctx_clone2.send_viewport_cmd(egui::ViewportCommand::Focus);
                            ctx_clone2.request_repaint();
                        }
                        _ => {}
                    }
                }
            });

            // ==================== 2. 后台流量监控与路由健康自动修复线程 ====================
            let state_for_monitor = state_app.clone();
            let ctx_for_monitor = egui_ctx.clone();

            thread::spawn(move || {
                let (init_selected, init_luids) = {
                    let state = state_for_monitor.read();
                    let luids: Vec<u64> = state.gateways.iter().map(|g| g.luid).collect();
                    (state.config.selected_interface_name.clone(), luids)
                };
                let mut calculator = SpeedCalculator::new(init_selected, &init_luids);
                let mut last_alarm_time: Option<Instant> = None;

                // 获取系统的语言
                let lang = {
                    let state = state_for_monitor.read();
                    state.lang
                };
                let mut is_first_check = true;
                let mut save_counter = 0; // 存盘防抖计数器
                let mut gateway_poll_counter = 0; // 网关变化巡检计数器（每 5 秒检测一次）
                // 主窗口可见性句柄：窗口隐藏时绝不请求重绘（否则会让事件循环空转一个核）
                let window_visible = {
                    let state = state_for_monitor.read();
                    state.window_visible.clone()
                };

                loop {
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

                    // 刷新计算网卡总流量速度，传入选中的网卡名称与带网关网卡 LUID 列表
                    let (rx_speed, tx_speed) = calculator.update(selected_name, &gateway_luids);

                    let mut config_save_needed = false;

                    {
                        let mut state = state_for_monitor.write();
                        state.current_rx_speed = rx_speed;
                        state.current_tx_speed = tx_speed;

                        // 1. 流量累加及日期跨天检测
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

                        // 当前秒产生流量累加到今日流量中 (MB)
                        let current_second_traffic_mb = rx_speed + tx_speed;
                        state.config.today_traffic_mb += current_second_traffic_mb;
                    }

                    // 2. Mbps 级别流量超限报警校验 (1 MB/s = 8 Mbps)
                    let rx_speed_mbps = rx_speed * 8.0;
                    if alarm_enabled && alarm_limit > 0.0 && rx_speed_mbps > alarm_limit {
                        let now = Instant::now();
                        let should_alarm = match last_alarm_time {
                            None => true,
                            Some(last) => now.duration_since(last) > Duration::from_secs(30), // 30秒报警静默期，防轰炸
                        };

                        if should_alarm {
                            last_alarm_time = Some(now);
                            // 弹出系统右下角气泡消息
                            let summary =
                                lang.t("⚠️ Simpleroute 流量报警", "⚠️ Simpleroute Traffic Alarm");
                            let body = if lang == crate::locale::Language::Zh {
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
                            let _ = notify_rust::Notification::new()
                                .summary(summary)
                                .body(&body)
                                .timeout(5000)
                                .show();
                        }
                    }

                    // 2.5 后台定时巡检网关变化（每 5 秒一次），实现动态 IP / 网卡切换自动联动
                    gateway_poll_counter += 1;
                    if gateway_poll_counter >= 5 {
                        gateway_poll_counter = 0;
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
                            let summary = refresh_gateways_and_sync(&state_for_monitor, true);
                            if !summary.updated_route_names.is_empty() {
                                let names = summary.updated_route_names.join("、");
                                let title = lang.t(
                                    "🔄 Simpleroute 网关已动态更新",
                                    "🔄 Simpleroute Gateway Updated",
                                );
                                let body = if lang == crate::locale::Language::Zh {
                                    format!("检测到网卡网关变更，已自动同步路由：[{}]", names)
                                } else {
                                    format!("Gateway change detected; synced routes: [{}]", names)
                                };
                                let _ = notify_rust::Notification::new()
                                    .summary(title)
                                    .body(&body)
                                    .timeout(4000)
                                    .show();
                            }
                        }
                    }

                    // 3. 路由运行状态自检与掉线自动恢复（每 10 分钟重试一次，共 3 次，失败后放弃）
                    {
                        let now = Instant::now();
                        let mut state = state_for_monitor.write();
                        let mut changed = false;
                        let mut give_up_notices: Vec<String> = Vec::new();
                        let cached_gateways = state.gateways.clone();

                        for route in state.config.routes.iter_mut() {
                            if !route.enabled {
                                // 已关闭的路由：保持“已放弃”的原因供用户查看，其余情况置为未启用
                                if route.status != RouteStatus::Inactive
                                    && !matches!(route.status, RouteStatus::Failed(_))
                                {
                                    route.status = RouteStatus::Inactive;
                                    changed = true;
                                }
                                route.reset_retry_state();
                                continue;
                            }

                            match route.status {
                                RouteStatus::Active => {
                                    // 每秒健康检查；意外丢失则立即执行第 1 次自动下发
                                    if !check_route_active(
                                        &route.target,
                                        &route.mask,
                                        &route.gateway,
                                    ) {
                                        route.status = RouteStatus::Verifying;
                                        route.retry_attempts = 1;
                                        route.next_retry_at = Some(now + ROUTE_RETRY_INTERVAL);
                                        changed = true;
                                        let r_clone = route.clone();
                                        let if_idx =
                                            resolve_route_if_index(route, &cached_gateways);
                                        thread::spawn(move || {
                                            let _ = add_route(&r_clone, if_idx);
                                        });
                                    }
                                }
                                RouteStatus::Verifying | RouteStatus::Inactive => {
                                    if check_route_active(
                                        &route.target,
                                        &route.mask,
                                        &route.gateway,
                                    ) {
                                        let prev_status = route.status.clone();
                                        route.status = RouteStatus::Active;
                                        route.reset_retry_state();
                                        changed = true;

                                        // 非首次检测，且是从验证中恢复为已生效，说明是掉线后自动重拉恢复成功
                                        if !is_first_check && prev_status != RouteStatus::Inactive {
                                            let r_name = route.name.clone();
                                            let summary = lang.t(
                                                "🔄 Simpleroute 路由已重建",
                                                "🔄 Simpleroute Route Rebuilt",
                                            );
                                            let body = if lang == crate::locale::Language::Zh {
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
                                            let _ = notify_rust::Notification::new()
                                                .summary(summary)
                                                .body(&body)
                                                .timeout(4000)
                                                .show();
                                        }
                                    } else if route.retry_attempts == 0 {
                                        // 首次进入验证：启动重载 / 刚启用 / 手动重新检测，立即下发第 1 次
                                        route.status = RouteStatus::Verifying;
                                        route.retry_attempts = 1;
                                        route.next_retry_at = Some(now + ROUTE_RETRY_INTERVAL);
                                        changed = true;
                                        let r_clone = route.clone();
                                        let if_idx =
                                            resolve_route_if_index(route, &cached_gateways);
                                        thread::spawn(move || {
                                            let _ = add_route(&r_clone, if_idx);
                                        });
                                    } else if route.next_retry_at.map_or(true, |t| now >= t) {
                                        // 距上次下发已满 10 分钟仍未生效：还有额度就再试，用完则放弃
                                        if route.retry_attempts >= ROUTE_MAX_ATTEMPTS {
                                            route.status = RouteStatus::Failed(
                                                if lang == crate::locale::Language::Zh {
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
                                            // 放弃后把开关变成关闭状态（并落盘），用户手动开启即开始新一轮重试
                                            route.enabled = false;
                                            changed = true;
                                            give_up_notices.push(route.name.clone());
                                        } else {
                                            route.retry_attempts += 1;
                                            route.next_retry_at = Some(now + ROUTE_RETRY_INTERVAL);
                                            changed = true;
                                            let r_clone = route.clone();
                                            let if_idx =
                                                resolve_route_if_index(route, &cached_gateways);
                                            thread::spawn(move || {
                                                let _ = add_route(&r_clone, if_idx);
                                            });
                                        }
                                    }
                                }
                                RouteStatus::Failed(_) => {
                                    // 已放弃自动重试，等用户手动开关或“重新检测网络”
                                }
                            }
                        }

                        if changed {
                            config_save_needed = true;
                        }

                        // 放弃自动重试时提示用户（在锁住状态块之后发通知，避免拖长持锁）
                        if !give_up_notices.is_empty() {
                            let summary = lang.t(
                                "⚠️ Simpleroute 路由恢复失败",
                                "⚠️ Simpleroute Route Recovery Failed",
                            );
                            for r_name in give_up_notices {
                                let body = if lang == crate::locale::Language::Zh {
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
                                let _ = notify_rust::Notification::new()
                                    .summary(summary)
                                    .body(&body)
                                    .timeout(6000)
                                    .show();
                            }
                        }
                    }

                    is_first_check = false;

                    // 4. 定期防抖存盘逻辑（合并流量保存和路由状态保存，10秒一次，保障性能）
                    save_counter += 1;
                    if save_counter >= 10 || config_save_needed {
                        save_counter = 0;
                        let state = state_for_monitor.read();
                        let _ = save_config(&state.config);
                    }

                    // 后台更新后主动唤醒 GUI 刷新界面数据，保持毫秒级流畅刷新
                    // 注意：只在主窗口可见时请求重绘。窗口隐藏时 winit 不产生任何帧，
                    // 而 eframe 仍会把 ControlFlow 留在 Poll 上 → 100% 单核空转（长跑 CPU 爆高的根因）
                    if window_visible.load(Ordering::Relaxed) {
                        ctx_for_monitor.request_repaint();
                    }

                    thread::sleep(Duration::from_secs(1));
                }
            });

            Ok(Box::new(SimplerouteApp::new(state_app, tray)))
        }),
    )
}
