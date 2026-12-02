use eframe::egui;
use parking_lot::RwLock;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;

use crate::config::{AppConfig, RouteItem, RouteStatus, save_config};
use crate::gateway::{
    GatewayOption, apply_default_gateway_metric, detect_active_default_ipv4_adapter,
};
use crate::locale::Language;
use crate::route_manager::{add_route, delete_route, format_cidr, parse_cidr_v4};
use crate::traffic::InterfaceInfo;

// 共享的应用程序状态
pub struct SharedState {
    pub config: AppConfig,
    pub current_rx_speed: f64,
    pub current_tx_speed: f64,
    /// 本机识别到的活跃网卡网关列表（启动、开窗、手动刷新与后台巡检时更新）
    pub gateways: Vec<GatewayOption>,
    /// 当前系统实际最优的 IPv4 默认出口网卡 GUID
    pub active_default_adapter_guid: Option<String>,
    /// 缓存的非回环网卡列表，供流量统计下拉选择复用
    pub interfaces: Vec<InterfaceInfo>,
    pub show_window_requested: Arc<std::sync::atomic::AtomicBool>,
    pub exit_requested: Arc<std::sync::atomic::AtomicBool>,
    /// 主窗口当前是否“应当可见”。
    /// 关键：窗口隐藏期间**绝对不允许**再产生任何待处理重绘请求
    /// （见 update() 末尾与 main.rs 监控线程），否则 eframe/winit 的
    /// 事件循环会把 ControlFlow 留在 Poll 上并 100% 空转一个 CPU 核。
    pub window_visible: Arc<std::sync::atomic::AtomicBool>,
    pub lang: Language,
}

pub struct SimplerouteApp {
    pub state: Arc<RwLock<SharedState>>,

    // 临时输入表单变量
    new_name: String,
    new_cidr: String,
    selected_route_gateway_guid: Option<String>,

    // 已有路由编辑弹窗状态
    editing_route_id: Option<String>,
    edit_name: String,
    edit_cidr: String,
    edit_gateway_guid: Option<String>,

    // 报警阈值的输入缓存（只有点“确认”或回车才写回配置，避免每帧重绑导致输入被覆盖）
    alarm_limit_input: String,

    error_message: Option<String>,
    success_message: Option<String>,
    message_timer: f64,

    logo_texture: Option<egui::TextureHandle>, // 缓存公司 Logo 图像纹理

    _tray: tray_icon::TrayIcon, // 用来维持托盘的生命周期，加下划线避免 unused 警告
    last_tooltip_text: String,  // 缓存上次设置的托盘 Tooltip，避免每一帧重复调用
    first_frame_hidden: bool,   // 是否已在第一帧强制进行隐藏，以实现静默启动
}

impl SimplerouteApp {
    pub fn new(state: Arc<RwLock<SharedState>>, tray: tray_icon::TrayIcon) -> Self {
        let (alarm_limit_input, default_route_gw_guid) = {
            let state = state.read();
            let first_v4 = state
                .gateways
                .iter()
                .find(|g| g.has_ipv4())
                .or_else(|| state.gateways.first())
                .map(|g| g.adapter_guid.clone());
            (format!("{:.1}", state.config.alarm_limit_mb), first_v4)
        };
        Self {
            state,
            new_name: String::new(),
            new_cidr: String::new(),
            selected_route_gateway_guid: default_route_gw_guid,
            editing_route_id: None,
            edit_name: String::new(),
            edit_cidr: String::new(),
            edit_gateway_guid: None,
            alarm_limit_input,
            error_message: None,
            success_message: None,
            message_timer: 0.0,
            logo_texture: None,
            _tray: tray,
            last_tooltip_text: String::new(),
            first_frame_hidden: false,
        }
    }

    /// 显示提示信息并在数秒后自动消除
    fn show_info_messages(&mut self, ui: &mut egui::Ui, dt: f64) {
        if self.error_message.is_some() || self.success_message.is_some() {
            self.message_timer -= dt;
            if self.message_timer <= 0.0 {
                self.error_message = None;
                self.success_message = None;
            }
        }

        if let Some(ref err) = self.error_message {
            egui::Frame::none()
                .fill(egui::Color32::from_rgba_unmultiplied(80, 20, 20, 200))
                .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(180, 50, 50)))
                .rounding(4.0)
                .inner_margin(8.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("❌").size(14.0));
                        ui.label(
                            egui::RichText::new(err)
                                .color(egui::Color32::WHITE)
                                .size(13.0),
                        );
                    });
                });
            ui.add_space(8.0);
        }

        if let Some(ref msg) = self.success_message {
            egui::Frame::none()
                .fill(egui::Color32::from_rgba_unmultiplied(20, 80, 20, 200))
                .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(50, 180, 50)))
                .rounding(4.0)
                .inner_margin(8.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("✅").size(14.0));
                        ui.label(
                            egui::RichText::new(msg)
                                .color(egui::Color32::WHITE)
                                .size(13.0),
                        );
                    });
                });
            ui.add_space(8.0);
        }
    }

    fn set_error(&mut self, msg: String) {
        self.error_message = Some(msg);
        self.success_message = None;
        self.message_timer = 5.0; // 5秒后自动关闭
    }

    fn set_success(&mut self, msg: String) {
        self.success_message = Some(msg);
        self.error_message = None;
        self.message_timer = 4.0; // 4秒后自动关闭
    }
}

/// 精美圆角 Toggle 切换开关小部件（支持禁用态，禁用时保留悬停提示）
fn custom_toggle_ui_enabled(ui: &mut egui::Ui, on: &mut bool, interactive: bool) -> egui::Response {
    let desired_size = egui::vec2(38.0, 18.0);
    let sense = if interactive {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(desired_size, sense);
    if interactive && response.clicked() {
        *on = !*on;
        response.mark_changed();
    }

    if ui.is_rect_visible(rect) {
        let how_on = ui.ctx().animate_bool(response.id, *on);

        // 交互颜色设计
        let bg_color = if !interactive {
            egui::Color32::from_rgb(48, 48, 56) // 禁用态：暗灰
        } else if *on {
            egui::Color32::from_rgb(46, 125, 50) // 开启时：典雅森林绿
        } else {
            egui::Color32::from_rgb(70, 70, 80) // 关闭时：现代深灰
        };

        let knob_color = if interactive {
            egui::Color32::WHITE
        } else {
            egui::Color32::from_rgb(130, 130, 140)
        };

        let radius = rect.height() / 2.0;
        ui.painter().rect_filled(rect, radius, bg_color);

        // 绘制滑块圆形
        let circle_x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), how_on);
        let center = egui::pos2(circle_x, rect.center().y);
        ui.painter().circle_filled(center, radius - 2.0, knob_color);
    }
    response
}

fn custom_toggle_ui(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    custom_toggle_ui_enabled(ui, on, true)
}

impl eframe::App for SimplerouteApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 本帧是否刚刚把窗口“隐藏”（移出屏幕）掉了。
        // 隐藏后 update() 不再被调用（屏幕外的窗口没人驱动重绘），这一帧**必须**跳过重绘请求，
        // 避免留下一个落到“无人绘制”状态上的到期重绘（eframe 会把事件循环留在
        // ControlFlow::Poll 上 → 100% 空转一个核，详见 win32_hide_window() 的注释）。
        let mut hiding_this_pass = false;
        let window_visible = {
            let state = self.state.read();
            state.window_visible.clone()
        };

        // 第一次渲染帧时，兵底式再移一次屏：确保无论 winit/UAC 初始化如何，窗口都停在屏幕外（静默启动）
        if !self.first_frame_hidden {
            self.first_frame_hidden = true;
            crate::win32_hide_window();
            window_visible.store(false, Ordering::Relaxed);
            hiding_this_pass = true;
        }

        // 懒加载公司 logo 纹理
        let logo_tex = self
            .logo_texture
            .get_or_insert_with(|| {
                let png_bytes = include_bytes!("img/logo32.png");
                let decoder = png::Decoder::new(&png_bytes[..]);
                let mut reader = decoder.read_info().unwrap();
                let mut buf = vec![0; reader.output_buffer_size()];
                let info = reader.next_frame(&mut buf).unwrap();
                let rgba = buf[..info.buffer_size()].to_vec();

                ctx.load_texture(
                    "logo32",
                    egui::ColorImage::from_rgba_unmultiplied(
                        [info.width as usize, info.height as usize],
                        &rgba,
                    ),
                    Default::default(),
                )
            })
            .clone();

        // 拦截点击右上角“关闭”按钮事件：取消窗口真正的退出关闭，改为仅将其隐藏（移出屏幕）
        if ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            crate::win32_hide_window();
            window_visible.store(false, Ordering::Relaxed);
            hiding_this_pass = true;
        }

        // 检查后台线程是否请求唤醒主窗口
        {
            let state = self.state.read();
            if state.show_window_requested.load(Ordering::Relaxed) {
                state.show_window_requested.store(false, Ordering::Relaxed);
                state.window_visible.store(true, Ordering::Relaxed);
                crate::win32_show_window();
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            if state.exit_requested.load(Ordering::Relaxed) {
                // 直接强行退出进程，避免 ViewportCommand::Close 被 close_requested 拦截
                let _ = crate::config::save_config(&state.config);
                std::process::exit(0);
            }
        }

        // 读取当前全局网速、配置与今日/昨日流量
        let (rx_speed, tx_speed, mut alarm_enabled, lang, today_traffic, yesterday_traffic) = {
            let state = self.state.read();
            (
                state.current_rx_speed,
                state.current_tx_speed,
                state.config.enable_alarm,
                state.lang,
                state.config.today_traffic_mb,
                state.config.yesterday_traffic_mb,
            )
        };

        // 动态更新系统托盘的 Tooltip，仅在内容确实改变时才更新，降低系统调用开销
        let tooltip_text = {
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
                // 压缩字数以完美适配 Windows 托盘单行显示阈值，避免系统强制换行
                Language::Zh => format!(
                    "御风 simpleroute 今日流量：{}（{}）",
                    today_traffic_str, diff_percent_str
                ),
                Language::En => format!(
                    "YF simpleroute Today: {} ({})",
                    today_traffic_str, diff_percent_str
                ),
            }
        };

        if tooltip_text != self.last_tooltip_text {
            let _ = self._tray.set_tooltip(Some(&tooltip_text));
            self.last_tooltip_text = tooltip_text;
        }

        // UI 风格设置：采用极富科技感的暗色微光色调
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = egui::Color32::from_rgb(18, 18, 22);
        visuals.widgets.noninteractive.bg_fill = egui::Color32::from_rgb(26, 26, 32);
        visuals.widgets.noninteractive.rounding = egui::Rounding::same(8.0);
        ctx.set_visuals(visuals);

        egui::CentralPanel::default().show(ctx, |ui| {
            let dt = ui.input(|i| i.stable_dt) as f64;

            // 顶部自定义精美无边框标题栏 (嵌入公司专属图标，支持视口平滑拖拽)
            let header_response = egui::Frame::none()
                .fill(egui::Color32::from_rgb(26, 26, 32))
                .inner_margin(egui::Margin {
                    left: 10.0,
                    right: 10.0,
                    top: 8.0,
                    bottom: 8.0,
                })
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        // 嵌入公司 Logo 纹理
                        ui.image((logo_tex.id(), egui::vec2(16.0, 16.0)));
                        ui.add_space(4.0);
                        // 标题名称
                        ui.label(egui::RichText::new("Simpleroute").strong().color(egui::Color32::from_rgb(0, 180, 216)).size(14.0));
                        ui.label(egui::RichText::new(lang.t("静态路由托盘管理器", "Tray Manager")).size(11.0).color(egui::Color32::from_rgb(130, 130, 140)));

                        // 窗口操作按钮：关闭按钮 (隐藏到托盘)
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            // 关闭按钮：字号放大并扩展 Hitbox 交互感应热区至 24x24 像素，显著提升点击命中率
                            let close_btn = ui.add(
                                egui::Button::new(egui::RichText::new("❌").size(12.0))
                                    .frame(false)
                                    .min_size(egui::vec2(24.0, 24.0))
                            );
                            if close_btn.clicked() {
                                crate::win32_hide_window();
                                window_visible.store(false, Ordering::Relaxed);
                                hiding_this_pass = true;
                            }
                        });
                    });
                }).response;

            // 剔除右侧 36 像素的关闭按钮区域，在左侧绝大部分标题栏区域内注册专属拖拽交互，提供极佳的手感
            let mut drag_rect = header_response.rect;
            drag_rect.max.x -= 36.0;
            let drag_response = ui.interact(drag_rect, ui.id().with("header_drag"), egui::Sense::drag());
            if drag_response.dragged() {
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }

            ui.add_space(4.0);

            // 提示信息栏
            self.show_info_messages(ui, dt);

            // 第一区域：网卡流量仪表盘
            egui::Frame::none()
                .fill(egui::Color32::from_rgb(26, 26, 32))
                .rounding(8.0)
                .inner_margin(12.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(lang.t("⚡ 网卡实时流量统计", "⚡ Real-time Network Traffic")).size(13.0).strong().color(egui::Color32::from_rgb(200, 200, 210)));

                        let (current_selected, interfaces) = {
                            let s = self.state.read();
                            (s.config.selected_interface_name.clone(), s.interfaces.clone())
                        };

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let selected_text = match current_selected.as_deref() {
                                Some(sel) => interfaces
                                    .iter()
                                    .find(|i| i.friendly_name == sel)
                                    .map(|i| {
                                        let icon = if i.is_wireless { "📶" } else { "🔌" };
                                        format!("{} {}", icon, i.display_name)
                                    })
                                    .unwrap_or_else(|| sel.to_string()),
                                None => {
                                    let default_wireless =
                                        interfaces.iter().find(|i| i.is_wireless && i.is_active);
                                    if let Some(dw) = default_wireless {
                                        if lang == Language::Zh {
                                            format!("📶 自动(无线): {}", dw.display_name)
                                        } else {
                                            format!("📶 Auto(Wifi): {}", dw.display_name)
                                        }
                                    } else if let Some(first_active) =
                                        interfaces.iter().find(|i| i.is_active)
                                    {
                                        if lang == Language::Zh {
                                            format!("🔌 自动(有线): {}", first_active.display_name)
                                        } else {
                                            format!("🔌 Auto(Wired): {}", first_active.display_name)
                                        }
                                    } else if lang == Language::Zh {
                                        "🔍 自动选择".to_string()
                                    } else {
                                        "🔍 Auto Select".to_string()
                                    }
                                }
                            };

                            egui::ComboBox::new("interface_select", "")
                                .selected_text(truncate_str(&selected_text, 20))
                                .width(220.0)
                                .show_ui(ui, |ui| {
                                    let is_default = current_selected.is_none();
                                    if ui
                                        .selectable_label(
                                            is_default,
                                            lang.t(
                                                "💡 默认无线网卡优先 (自动)",
                                                "💡 Default Wireless Card Priority (Auto)",
                                            ),
                                        )
                                        .clicked()
                                    {
                                        {
                                            let mut state = self.state.write();
                                            state.config.selected_interface_name = None;
                                            let _ = save_config(&state.config);
                                        }
                                        self.set_success(
                                            lang.t(
                                                "已切换为默认无线网卡优先模式！",
                                                "Switched to default wireless card priority mode!",
                                            )
                                            .to_string(),
                                        );
                                    }

                                    if !interfaces.is_empty() {
                                        ui.separator();
                                    }

                                    for interface in interfaces {
                                        let icon = if interface.is_wireless { "📶" } else { "🔌" };
                                        let label_text = format!(
                                            "{} {} ({})",
                                            icon,
                                            interface.display_name,
                                            truncate_str(&interface.friendly_name, 26)
                                        );

                                        let is_selected = current_selected.as_ref()
                                            == Some(&interface.friendly_name);
                                        if ui.selectable_label(is_selected, label_text).clicked() {
                                            {
                                                let mut state = self.state.write();
                                                state.config.selected_interface_name =
                                                    Some(interface.friendly_name.clone());
                                                let _ = save_config(&state.config);
                                            }
                                            let success_msg = if lang == Language::Zh {
                                                format!(
                                                    "已成功切换监听网卡为：{}",
                                                    interface.display_name
                                                )
                                            } else {
                                                format!(
                                                    "Successfully switched interface to: {}",
                                                    interface.display_name
                                                )
                                            };
                                            self.set_success(success_msg);
                                        }
                                    }
                                });
                        });
                    });
                    ui.add_space(6.0);

                    ui.columns(2, |columns| {
                        // 接收流量卡片
                        egui::Frame::none()
                            .fill(egui::Color32::from_rgb(32, 40, 45))
                            .rounding(6.0)
                            .inner_margin(8.0)
                            .show(&mut columns[0], |ui| {
                                ui.label(egui::RichText::new(lang.t("📥 下载速率", "📥 Download Rate")).size(11.0).color(egui::Color32::from_rgb(120, 180, 200)));
                                ui.add_space(4.0);
                                ui.label(egui::RichText::new(format!("{:.2} Mbps", rx_speed * 8.0)).size(20.0).strong().color(egui::Color32::from_rgb(0, 180, 160)));
                            });

                        // 发送流量卡片
                        egui::Frame::none()
                            .fill(egui::Color32::from_rgb(40, 32, 45))
                            .rounding(6.0)
                            .inner_margin(8.0)
                            .show(&mut columns[1], |ui| {
                                ui.label(egui::RichText::new(lang.t("📤 上传速率", "📤 Upload Rate")).size(11.0).color(egui::Color32::from_rgb(180, 120, 200)));
                                ui.add_space(4.0);
                                ui.label(egui::RichText::new(format!("{:.2} Mbps", tx_speed * 8.0)).size(20.0).strong().color(egui::Color32::from_rgb(180, 50, 180)));
                            });
                    });

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(6.0);

                    // 流量报警阈值设置
                    let mut alarm_confirm_requested = false;
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(lang.t("流量超额弹窗报警:", "Traffic Limit Alert:")).size(12.0));
                        if custom_toggle_ui(ui, &mut alarm_enabled).changed() {
                            let mut state = self.state.write();
                            state.config.enable_alarm = alarm_enabled;
                            let _ = save_config(&state.config);
                        }

                        ui.add_space(12.0);
                        ui.label(egui::RichText::new(lang.t("报警值 (Mbps):", "Alarm Value (Mbps):")).size(12.0));

                        // 输入框绑定持久化的 self.alarm_limit_input，只有“确认”或回车才生效
                        let limit_edit = ui.add(
                            egui::TextEdit::singleline(&mut self.alarm_limit_input)
                                .desired_width(50.0)
                        );
                        if limit_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            alarm_confirm_requested = true;
                        }
                        if ui
                            .button(egui::RichText::new(lang.t("确认", "OK")).size(11.0))
                            .clicked()
                        {
                            alarm_confirm_requested = true;
                        }
                    });

                    if alarm_confirm_requested {
                        let raw = self.alarm_limit_input.trim().to_string();
                        match f64::from_str(&raw) {
                            Ok(v) if v.is_finite() && v > 0.0 => {
                                self.alarm_limit_input = format!("{:.1}", v);
                                {
                                    let mut state = self.state.write();
                                    state.config.alarm_limit_mb = v;
                                    let _ = save_config(&state.config);
                                }
                                let msg = if lang == Language::Zh {
                                    format!("报警阈值已更新为 {:.1} Mbps", v)
                                } else {
                                    format!("Alarm limit updated to {:.1} Mbps", v)
                                };
                                self.set_success(msg);
                            }
                            _ => {
                                self.set_error(lang.t(
                                    "报警值必须是大于 0 的数字",
                                    "Alarm value must be a positive number",
                                ).to_string());
                            }
                        }
                    }
                });

            ui.add_space(8.0);

            // 第一点五区域：默认网络出口网关配置 & 手动刷新地址
            let (gateways, configured_default_guid, active_default_guid) = {
                let s = self.state.read();
                (
                    s.gateways.clone(),
                    s.config.default_gateway_adapter_guid.clone(),
                    s.active_default_adapter_guid.clone(),
                )
            };

            // 若当前表单选中的网关不在最新列表中，自动回退到第一个可用 IPv4 网关
            if self
                .selected_route_gateway_guid
                .as_ref()
                .is_none_or(|guid| !gateways.iter().any(|g| &g.adapter_guid == guid))
            {
                self.selected_route_gateway_guid = gateways
                    .iter()
                    .find(|g| g.has_ipv4())
                    .or_else(|| gateways.first())
                    .map(|g| g.adapter_guid.clone());
            }

            let mut default_gateway_action: Option<Option<String>> = None;
            let mut refresh_clicked = false;

            egui::Frame::none()
                .fill(egui::Color32::from_rgb(26, 26, 32))
                .rounding(8.0)
                .inner_margin(10.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(lang.t("🌐 默认出口网关", "🌐 Default Gateway"))
                                .size(12.5)
                                .strong()
                                .color(egui::Color32::from_rgb(200, 200, 210)),
                        );

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let refresh_btn = ui.button(
                                egui::RichText::new(lang.t("🔄 刷新地址", "🔄 Refresh"))
                                    .size(11.0)
                                    .color(egui::Color32::from_rgb(0, 200, 230)),
                            );
                            if refresh_btn.clicked() {
                                refresh_clicked = true;
                            }
                        });
                    });

                    ui.add_space(6.0);

                    let default_selected_text = match configured_default_guid.as_deref() {
                        None => lang
                            .t("💡 系统自动（恢复默认跃点）", "💡 System Auto (Automatic Metric)")
                            .to_string(),
                        Some(guid) => gateways
                            .iter()
                            .find(|g| g.adapter_guid == guid)
                            .map(|g| g.display_label(lang))
                            .unwrap_or_else(|| {
                                lang.t("⚠ 已配置网卡当前未连接", "⚠ Configured adapter offline")
                                    .to_string()
                            }),
                    };

                    egui::ComboBox::new("default_gateway_select", "")
                        .selected_text(truncate_str(&default_selected_text, 44))
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(
                                    configured_default_guid.is_none(),
                                    lang.t(
                                        "💡 系统自动（恢复默认跃点）",
                                        "💡 System Auto (Automatic Metric)",
                                    ),
                                )
                                .clicked()
                            {
                                default_gateway_action = Some(None);
                            }

                            if !gateways.is_empty() {
                                ui.separator();
                            }

                            for gw in &gateways {
                                let mut text = gw.display_label(lang);
                                if !gw.has_ipv4() {
                                    text.push_str(lang.t(" (仅 IPv6)", " (IPv6 only)"));
                                }
                                let is_selected = configured_default_guid.as_deref()
                                    == Some(gw.adapter_guid.as_str());
                                if ui.selectable_label(is_selected, text).clicked() {
                                    default_gateway_action = Some(Some(gw.adapter_guid.clone()));
                                }
                            }
                        });

                    ui.add_space(4.0);
                    let active_text = match active_default_guid.as_deref().and_then(|guid| {
                        gateways.iter().find(|g| g.adapter_guid == guid)
                    }) {
                        Some(gw) => match lang {
                            Language::Zh => format!("当前实际默认出口：{}", gw.display_label(lang)),
                            Language::En => format!("Active Default Gateway: {}", gw.display_label(lang)),
                        },
                        None => lang
                            .t("当前未检测到可用的 IPv4 默认网关", "No active IPv4 default gateway detected")
                            .to_string(),
                    };
                    ui.label(
                        egui::RichText::new(active_text)
                            .size(10.5)
                            .color(egui::Color32::from_rgb(135, 145, 160)),
                    );
                });

            if refresh_clicked {
                let summary = crate::refresh_gateways_and_sync(&self.state, true);
                if let Some(err) = summary.default_metric_error {
                    self.set_error(err);
                } else if !summary.updated_route_names.is_empty() {
                    let msg = if lang == Language::Zh {
                        format!(
                            "已刷新 {} 个网关，并自动更新 {} 条路由的动态网关",
                            summary.gateway_count,
                            summary.updated_route_names.len()
                        )
                    } else {
                        format!(
                            "Refreshed {} gateway(s) and synced {} dynamic route(s)",
                            summary.gateway_count,
                            summary.updated_route_names.len()
                        )
                    };
                    self.set_success(msg);
                } else {
                    let msg = if lang == Language::Zh {
                        format!("已刷新本机网关地址，共识别 {} 个活跃网关", summary.gateway_count)
                    } else {
                        format!("Refreshed gateways: {} active gateway(s) found", summary.gateway_count)
                    };
                    self.set_success(msg);
                }
            }

            if let Some(target_guid) = default_gateway_action {
                match apply_default_gateway_metric(target_guid.as_deref(), &gateways) {
                    Ok(()) => {
                        let new_active = detect_active_default_ipv4_adapter(&gateways);
                        {
                            let mut s = self.state.write();
                            s.config.default_gateway_adapter_guid = target_guid.clone();
                            s.active_default_adapter_guid = new_active;
                            let _ = save_config(&s.config);
                        }
                        let msg = match target_guid.as_deref().and_then(|guid| {
                            gateways.iter().find(|g| g.adapter_guid == guid)
                        }) {
                            Some(gw) => match lang {
                                Language::Zh => format!("默认出口已切换为：{}", gw.display_label(lang)),
                                Language::En => format!("Default gateway set to: {}", gw.display_label(lang)),
                            },
                            None => lang
                                .t(
                                    "默认出口已恢复为系统自动跃点模式",
                                    "Default gateway restored to automatic metric",
                                )
                                .to_string(),
                        };
                        self.set_success(msg);
                    }
                    Err(e) => {
                        self.set_error(e);
                    }
                }
            }

            ui.add_space(8.0);

            // 第二区域：静态路由管理列表
            ui.label(egui::RichText::new(lang.t("📌 静态路由配置列表", "📌 Static Route Configurations")).size(13.0).strong().color(egui::Color32::from_rgb(200, 200, 210)));
            ui.add_space(4.0);

            let mut routes_to_delete = Vec::new();
            let mut route_toggle_events = Vec::new();
            let mut route_to_edit: Option<RouteItem> = None;

            egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
                let mut state = self.state.write();
                let routes = &mut state.config.routes;

                if routes.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(20.0);
                        ui.label(egui::RichText::new(lang.t("暂无路由配置，可在下方表单新增", "No configuration found, add one below")).color(egui::Color32::GRAY).italics());
                        ui.add_space(20.0);
                    });
                } else {
                    for (index, route) in routes.iter_mut().enumerate() {
                        let card_color = if route.enabled {
                            egui::Color32::from_rgb(24, 28, 38) // 开启时：科技微蓝背景
                        } else {
                            egui::Color32::from_rgb(22, 22, 26)  // 关闭时：沉静深灰背景
                        };

                        egui::Frame::none()
                            .fill(card_color)
                            .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(45, 45, 55)))
                            .rounding(6.0)
                            .inner_margin(8.0)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    // 别名与基本信息
                                    ui.vertical(|ui| {
                                        ui.horizontal(|ui| {
                                            ui.label(egui::RichText::new(&route.name).size(13.0).strong().color(egui::Color32::WHITE));

                                            // 生效状态小药丸
                                            match route.status {
                                                RouteStatus::Inactive => {
                                                    ui.label(egui::RichText::new(lang.t(" 未启用 ", " Inactive ")).size(10.0).background_color(egui::Color32::from_rgb(70, 70, 75)).color(egui::Color32::LIGHT_GRAY));
                                                }
                                                RouteStatus::Verifying => {
                                                    ui.label(egui::RichText::new(lang.t(" ⏳ 验证中 ", " ⏳ Verifying ")).size(10.0).background_color(egui::Color32::from_rgb(13, 71, 161)).color(egui::Color32::WHITE));
                                                }
                                                RouteStatus::Active => {
                                                    ui.label(egui::RichText::new(lang.t(" ✅ 已生效 ", " ✅ Active ")).size(10.0).background_color(egui::Color32::from_rgb(46, 125, 50)).color(egui::Color32::WHITE));
                                                }
                                                RouteStatus::Failed(ref err) => {
                                                    let label = ui.label(egui::RichText::new(lang.t(" ❌ 失败 ", " ❌ Failed ")).size(10.0).background_color(egui::Color32::from_rgb(198, 40, 40)).color(egui::Color32::WHITE));

                                                    let err_text = if lang == Language::Zh {
                                                        let err_zh = if err.contains("验证失败: 活跃路由表中未找到匹配条目") {
                                                            "验证失败: 活跃路由表中未找到匹配条目"
                                                        } else {
                                                            err
                                                        };
                                                        format!("详细原因: {}", err_zh)
                                                    } else {
                                                        let err_en = if err.contains("验证失败: 活跃路由表中未找到匹配条目") {
                                                            "Verification failed: No matching entry in routing table"
                                                        } else {
                                                            err
                                                        };
                                                        format!("Reason: {}", err_en)
                                                    };
                                                    label.on_hover_text(err_text);
                                                }
                                            }
                                        });
                                        ui.add_space(2.0);
                                        let cidr_text = format_cidr(&route.target, &route.mask);
                                        let gw_text = match route.adapter_name.as_deref() {
                                            Some(name) if !name.is_empty() => {
                                                format!("{} ({})", name, route.gateway)
                                            }
                                            _ => route.gateway.clone(),
                                        };
                                        let detail_text = if lang == Language::Zh {
                                            format!("目标: {}  网关: {}", cidr_text, gw_text)
                                        } else {
                                            format!("Target: {}  Gateway: {}", cidr_text, gw_text)
                                        };
                                        ui.label(egui::RichText::new(detail_text).size(11.0).color(egui::Color32::from_rgb(170, 170, 180)));
                                    });

                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        // 删除按钮
                                        if ui
                                            .button(
                                                egui::RichText::new("🗑")
                                                    .color(egui::Color32::from_rgb(220, 80, 80)),
                                            )
                                            .on_hover_text(lang.t("删除路由", "Delete Route"))
                                            .clicked()
                                        {
                                            routes_to_delete.push(index);
                                        }

                                        ui.add_space(4.0);

                                        // 编辑按钮
                                        if ui
                                            .button(
                                                egui::RichText::new("✏")
                                                    .color(egui::Color32::from_rgb(100, 190, 240)),
                                            )
                                            .on_hover_text(lang.t("编辑路由与网关", "Edit Route & Gateway"))
                                            .clicked()
                                        {
                                            route_to_edit = Some(route.clone());
                                        }

                                        ui.add_space(6.0);

                                        // 开关：若配置的网关当前在系统中不存在，保持无法开启状态并给出悬停提示
                                        let gw_available =
                                            crate::is_route_gateway_available(route, &gateways);
                                        let mut is_enabled = if gw_available {
                                            route.enabled
                                        } else {
                                            false
                                        };
                                        let toggle_resp = custom_toggle_ui_enabled(
                                            ui,
                                            &mut is_enabled,
                                            gw_available,
                                        );
                                        if !gw_available {
                                            let tip = if lang == Language::Zh {
                                                format!(
                                                    "配置的网关 ({}) 当前不存在或网卡未连接，无法开启。\n请先点击“刷新地址”或点击右侧 ✏ 按钮编辑更换可用网关。",
                                                    route.gateway
                                                )
                                            } else {
                                                format!(
                                                    "Configured gateway ({}) is unavailable or offline and cannot be enabled.\nClick Refresh or use ✏ to select an available gateway.",
                                                    route.gateway
                                                )
                                            };
                                            toggle_resp.on_hover_text(tip);
                                        } else if toggle_resp.changed() {
                                            route_toggle_events.push((index, is_enabled));
                                        }
                                    });
                                });
                            });
                        ui.add_space(4.0);
                    }
                }
            });

            // 打开编辑弹窗：预填当前路由的别名、CIDR 与对应网关
            if let Some(edit_item) = route_to_edit {
                self.editing_route_id = Some(edit_item.id.clone());
                self.edit_name = edit_item.name.clone();
                self.edit_cidr = format_cidr(&edit_item.target, &edit_item.mask);
                self.edit_gateway_guid = edit_item
                    .adapter_guid
                    .as_deref()
                    .and_then(|guid| gateways.iter().find(|g| g.adapter_guid == guid))
                    .or_else(|| {
                        gateways
                            .iter()
                            .find(|g| g.ipv4_gateway.as_deref() == Some(edit_item.gateway.as_str()))
                    })
                    .or_else(|| gateways.iter().find(|g| g.has_ipv4()))
                    .or_else(|| gateways.first())
                    .map(|g| g.adapter_guid.clone());
            }

            // 处理路由删除与快捷开关事件（在释放锁后运行系统命令，避免锁竞争死锁）
            if !routes_to_delete.is_empty() || !route_toggle_events.is_empty() {
                let mut state = self.state.write();
                let cached_gateways = state.gateways.clone();

                // 处理删除
                for &index in routes_to_delete.iter().rev() {
                    let route = state.config.routes.remove(index);
                    if self.editing_route_id.as_deref() == Some(route.id.as_str()) {
                        self.editing_route_id = None;
                    }
                    if route.enabled {
                        let target = route.target.clone();
                        let mask = route.mask.clone();
                        let gw = route.gateway.clone();
                        thread::spawn(move || {
                            let _ = delete_route(&target, &mask, Some(&gw));
                        });
                    }
                }

                // 处理快捷开关
                for (index, new_val) in route_toggle_events {
                    if let Some(route) = state.config.routes.get_mut(index) {
                        if new_val && !crate::is_route_gateway_available(route, &cached_gateways) {
                            route.enabled = false;
                            route.status = RouteStatus::Inactive;
                            route.reset_retry_state();
                            continue;
                        }
                        route.enabled = new_val;
                        route.reset_retry_state();
                        if new_val {
                            // 启用前优先同步绑定网卡的最新动态 IPv4 网关
                            if let Some(ref guid) = route.adapter_guid {
                                if let Some(gw) = cached_gateways.iter().find(|g| &g.adapter_guid == guid) {
                                    if let Some(ref latest_v4) = gw.ipv4_gateway {
                                        route.gateway = latest_v4.clone();
                                    }
                                    route.adapter_name = Some(gw.adapter_short_label(lang));
                                }
                            }
                            // 立即下发第 1 次；若未生效，后续由监控线程按“10 分钟一次、共 3 次”重试
                            route.status = RouteStatus::Verifying;
                            route.retry_attempts = 1;
                            route.next_retry_at =
                                Some(std::time::Instant::now() + crate::config::ROUTE_RETRY_INTERVAL);
                            let route_clone = route.clone();
                            let if_idx = crate::resolve_route_if_index(route, &cached_gateways);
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

                let _ = save_config(&state.config);
            }

            ui.add_space(8.0);

            // 第三区域：配置快捷添加表单（CIDR + 网卡网关下拉选择）
            egui::Frame::none()
                .fill(egui::Color32::from_rgb(26, 26, 32))
                .rounding(8.0)
                .inner_margin(10.0)
                .show(ui, |ui| {
                    ui.label(egui::RichText::new(lang.t("➕ 添加新静态路由", "➕ Add New Static Route")).size(12.0).strong().color(egui::Color32::from_rgb(0, 180, 216)));
                    ui.add_space(4.0);

                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(egui::RichText::new(lang.t("目标 IP / 网段 *", "Target IP / CIDR *")).size(10.0));
                            ui.add(
                                egui::TextEdit::singleline(&mut self.new_cidr)
                                    .hint_text(lang.t("例如 123.0.0.1/32 或 123.0.0.0/24", "e.g. 123.0.0.1/32 or 123.0.0.0/24"))
                                    .desired_width(240.0),
                            );
                        });
                        ui.add_space(8.0);
                        ui.vertical(|ui| {
                            ui.label(egui::RichText::new(lang.t("路由别名", "Alias")).size(10.0));
                            ui.add(
                                egui::TextEdit::singleline(&mut self.new_name)
                                    .hint_text(lang.t("例如 公司测试网络", "e.g. Test Net"))
                                    .desired_width(180.0),
                            );
                        });
                    });

                    ui.add_space(6.0);

                    ui.label(egui::RichText::new(lang.t("出口网关（按网卡自动识别）*", "Gateway Adapter *")).size(10.0));
                    let route_gw_selected_text = self
                        .selected_route_gateway_guid
                        .as_deref()
                        .and_then(|guid| gateways.iter().find(|g| g.adapter_guid == guid))
                        .map(|g| g.display_label(lang))
                        .unwrap_or_else(|| {
                            lang.t("请点击上方“刷新地址”识别本机网关", "Click Refresh to detect gateways")
                                .to_string()
                        });

                    egui::ComboBox::new("route_gateway_select", "")
                        .selected_text(truncate_str(&route_gw_selected_text, 44))
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            if gateways.is_empty() {
                                ui.label(
                                    egui::RichText::new(lang.t("未检测到可用网关", "No available gateways"))
                                        .color(egui::Color32::GRAY),
                                );
                            } else {
                                for gw in &gateways {
                                    let mut text = gw.display_label(lang);
                                    if !gw.has_ipv4() {
                                        text.push_str(lang.t(" (仅 IPv6)", " (IPv6 only)"));
                                    }
                                    let is_selected = self.selected_route_gateway_guid.as_deref()
                                        == Some(gw.adapter_guid.as_str());
                                    if ui.selectable_label(is_selected, text).clicked() {
                                        self.selected_route_gateway_guid = Some(gw.adapter_guid.clone());
                                    }
                                }
                            }
                        });

                    ui.add_space(8.0);

                    // 精美的蓝紫色渐变添加按钮
                    let btn_text = lang.t(" 新 增 静 态 路 由 ", " ADD STATIC ROUTE ");
                    let add_button = egui::Button::new(
                        egui::RichText::new(btn_text)
                            .strong()
                            .color(egui::Color32::WHITE)
                    )
                    .fill(egui::Color32::from_rgb(13, 71, 161));

                    ui.vertical_centered_justified(|ui| {
                        if ui.add(add_button).clicked() {
                            let (target, mask, prefix_len) = match parse_cidr_v4(&self.new_cidr) {
                                Ok(parsed) => parsed,
                                Err(err) => {
                                    self.set_error(err);
                                    return;
                                }
                            };

                            let Some(selected_gw) = self
                                .selected_route_gateway_guid
                                .as_deref()
                                .and_then(|guid| gateways.iter().find(|g| g.adapter_guid == guid))
                            else {
                                self.set_error(
                                    lang.t(
                                        "请先选择一个可用的出口网关",
                                        "Please select an available gateway adapter",
                                    )
                                    .to_string(),
                                );
                                return;
                            };

                            let Some(gateway_ip) = selected_gw.ipv4_gateway.clone() else {
                                self.set_error(
                                    lang.t(
                                        "所选网卡当前仅有 IPv6 网关，无法承载 IPv4 静态路由",
                                        "Selected adapter only has an IPv6 gateway and cannot route IPv4 targets",
                                    )
                                    .to_string(),
                                );
                                return;
                            };

                            let mut name = self.new_name.trim().to_string();
                            if name.is_empty() {
                                name = if lang == Language::Zh {
                                    format!("路由-{}/{}", target, prefix_len)
                                } else {
                                    format!("Route-{}/{}", target, prefix_len)
                                };
                            }

                            // 1. 检查相同目标网段 (target + mask) 是否已存在，防止重复添加
                            let exists = self
                                .state
                                .read()
                                .config
                                .routes
                                .iter()
                                .any(|r| r.target == target && r.mask == mask);
                            if exists {
                                let err_msg = if lang == Language::Zh {
                                    format!("目标网段 {}/{} 已经存在配置列表中", target, prefix_len)
                                } else {
                                    format!("Target {}/{} already exists in the configurations", target, prefix_len)
                                };
                                self.set_error(err_msg);
                                return;
                            }

                            // 2. 构造新路由项（绑定网卡 GUID，支持动态 IP 自动同步）
                            let new_item = RouteItem {
                                id: format!(
                                    "{}-{}-{}",
                                    target.replace('.', "-"),
                                    prefix_len,
                                    chrono::Local::now().timestamp_millis()
                                ),
                                name,
                                target,
                                mask,
                                gateway: gateway_ip,
                                adapter_guid: Some(selected_gw.adapter_guid.clone()),
                                adapter_name: Some(selected_gw.adapter_short_label(lang)),
                                enabled: false,
                                status: RouteStatus::Inactive,
                                retry_attempts: 0,
                                next_retry_at: None,
                            };

                            // 3. 写入配置并保存
                            {
                                let mut state = self.state.write();
                                state.config.routes.push(new_item);
                                let _ = save_config(&state.config);
                            }

                            // 4. 清除临时输入并显示成功提示
                            self.new_cidr.clear();
                            self.new_name.clear();

                            self.set_success(lang.t("静态路由配置已成功添加到本地！", "Static route config added successfully!").to_string());
                        }
                    });
                });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            // 流量统计累加与昨日/今日对比 (MB)

            // 计算环比波动 (今日与昨日相比)
            let (diff_text, diff_color) = if yesterday_traffic == 0.0 {
                if today_traffic == 0.0 {
                    ("0.0%".to_string(), egui::Color32::from_rgb(150, 150, 160)) // 灰色
                } else {
                    ("+100.0%".to_string(), egui::Color32::from_rgb(220, 80, 80)) // 红色
                }
            } else {
                let diff = (today_traffic - yesterday_traffic) / yesterday_traffic * 100.0;
                if diff > 0.0 {
                    (format!("+{:.1}%", diff), egui::Color32::from_rgb(220, 80, 80)) // 红色
                } else if diff < 0.0 {
                    (format!("{:.1}%", diff), egui::Color32::from_rgb(46, 125, 50)) // 绿色
                } else {
                    ("0.0%".to_string(), egui::Color32::from_rgb(150, 150, 160)) // 灰色
                }
            };

            // 绘制昨日/今日总流量与环比对比
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(lang.t("今日流量: ", "Today: ")).size(10.0).color(egui::Color32::from_rgb(160, 160, 170)));
                ui.label(egui::RichText::new(format_traffic(today_traffic)).size(10.5).strong().color(egui::Color32::WHITE));

                ui.add_space(6.0);
                ui.label(egui::RichText::new("|").size(10.0).color(egui::Color32::from_rgb(60, 60, 70)));
                ui.add_space(6.0);

                ui.label(egui::RichText::new(lang.t("昨日流量: ", "Yesterday: ")).size(10.0).color(egui::Color32::from_rgb(160, 160, 170)));
                ui.label(egui::RichText::new(format_traffic(yesterday_traffic)).size(10.5).strong().color(egui::Color32::WHITE));

                ui.add_space(6.0);
                ui.label(egui::RichText::new("|").size(10.0).color(egui::Color32::from_rgb(60, 60, 70)));
                ui.add_space(6.0);

                ui.label(egui::RichText::new(lang.t("环比对比: ", "Change: ")).size(10.0).color(egui::Color32::from_rgb(160, 160, 170)));
                ui.label(egui::RichText::new(diff_text).size(10.5).strong().color(diff_color));
            });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);

            // 底部归属与联系信息
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(lang.t("产品归属：衢州御风科技有限公司", "Powered by: Quzhou Yufeng Technology Co., Ltd.")).size(10.0).color(egui::Color32::from_rgb(120, 120, 130)));
                ui.label(egui::RichText::new("|").size(10.0).color(egui::Color32::from_rgb(80, 80, 90)));
                ui.hyperlink_to(
                    egui::RichText::new("www.yftec.top").size(10.0).color(egui::Color32::from_rgb(0, 180, 216)),
                    "http://www.yftec.top"
                );
                ui.label(egui::RichText::new("|").size(10.0).color(egui::Color32::from_rgb(80, 80, 90)));
                ui.label(egui::RichText::new(lang.t("邮箱：admin@yftec.top", "Email: admin@yftec.top")).size(10.0).color(egui::Color32::from_rgb(120, 120, 130)));
            });
        });

        // 已有静态路由编辑弹窗（支持修改目标 CIDR、别名与下拉选择出口网关）
        if let Some(edit_id) = self.editing_route_id.clone() {
            let gateways = self.state.read().gateways.clone();
            let mut open = true;
            let mut save_clicked = false;
            let mut cancel_clicked = false;

            egui::Window::new(lang.t("✏️ 编辑静态路由", "✏️ Edit Static Route"))
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .default_width(400.0)
                .min_width(380.0)
                .max_width(420.0)
                .show(ctx, |ui| {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(lang.t("路由别名", "Alias")).size(11.0));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.edit_name)
                            .hint_text(lang.t("例如 公司测试网络", "e.g. Test Net"))
                            .desired_width(ui.available_width()),
                    );

                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(lang.t("目标 IP / 网段 *", "Target IP / CIDR *"))
                            .size(11.0),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.edit_cidr)
                            .hint_text(lang.t(
                                "例如 123.0.0.1/32 或 123.0.0.0/24",
                                "e.g. 123.0.0.1/32 or 123.0.0.0/24",
                            ))
                            .desired_width(ui.available_width()),
                    );

                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(lang.t("出口网关（下拉选择）*", "Gateway Adapter *"))
                            .size(11.0),
                    );

                    let edit_gw_selected_text = self
                        .edit_gateway_guid
                        .as_deref()
                        .and_then(|guid| gateways.iter().find(|g| g.adapter_guid == guid))
                        .map(|g| g.display_label(lang))
                        .unwrap_or_else(|| {
                            lang.t("请选择可用的本机网关", "Select an available gateway")
                                .to_string()
                        });

                    egui::ComboBox::new("edit_route_gateway_select", "")
                        .selected_text(truncate_str(&edit_gw_selected_text, 40))
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            if gateways.is_empty() {
                                ui.label(
                                    egui::RichText::new(
                                        lang.t("未检测到可用网关", "No available gateways"),
                                    )
                                    .color(egui::Color32::GRAY),
                                );
                            } else {
                                for gw in &gateways {
                                    let mut text = gw.display_label(lang);
                                    if !gw.has_ipv4() {
                                        text.push_str(lang.t(" (仅 IPv6)", " (IPv6 only)"));
                                    }
                                    let is_selected = self.edit_gateway_guid.as_deref()
                                        == Some(gw.adapter_guid.as_str());
                                    if ui.selectable_label(is_selected, text).clicked() {
                                        self.edit_gateway_guid = Some(gw.adapter_guid.clone());
                                    }
                                }
                            }
                        });

                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new(lang.t(" 保存修改 ", " Save "))
                                            .strong()
                                            .color(egui::Color32::WHITE),
                                    )
                                    .fill(egui::Color32::from_rgb(13, 71, 161)),
                                )
                                .clicked()
                            {
                                save_clicked = true;
                            }
                            ui.add_space(6.0);
                            if ui
                                .button(egui::RichText::new(lang.t("取消", "Cancel")).size(12.0))
                                .clicked()
                            {
                                cancel_clicked = true;
                            }
                        });
                    });
                });

            if !open || cancel_clicked {
                self.editing_route_id = None;
            } else if save_clicked {
                match parse_cidr_v4(&self.edit_cidr) {
                    Err(err) => self.set_error(err),
                    Ok((target, mask, prefix_len)) => {
                        let selected_gw = self
                            .edit_gateway_guid
                            .as_deref()
                            .and_then(|guid| gateways.iter().find(|g| g.adapter_guid == guid));

                        if let Some(selected_gw) = selected_gw {
                            if let Some(gateway_ip) = selected_gw.ipv4_gateway.clone() {
                                let mut new_name = self.edit_name.trim().to_string();
                                if new_name.is_empty() {
                                    new_name = if lang == Language::Zh {
                                        format!("路由-{}/{}", target, prefix_len)
                                    } else {
                                        format!("Route-{}/{}", target, prefix_len)
                                    };
                                }

                                // 查重：排除正在编辑的这条路由本身
                                let duplicate = self.state.read().config.routes.iter().any(|r| {
                                    r.id != edit_id && r.target == target && r.mask == mask
                                });
                                if duplicate {
                                    let err_msg = if lang == Language::Zh {
                                        format!(
                                            "目标网段 {}/{} 已存在于其他路由配置中",
                                            target, prefix_len
                                        )
                                    } else {
                                        format!(
                                            "Target {}/{} already exists in another route",
                                            target, prefix_len
                                        )
                                    };
                                    self.set_error(err_msg);
                                } else {
                                    let mut rebuild_task: Option<(
                                        String,
                                        String,
                                        String,
                                        RouteItem,
                                        u32,
                                    )> = None;
                                    {
                                        let mut state = self.state.write();
                                        if let Some(route) =
                                            state.config.routes.iter_mut().find(|r| r.id == edit_id)
                                        {
                                            let old_target = route.target.clone();
                                            let old_mask = route.mask.clone();
                                            let old_gw = route.gateway.clone();
                                            let route_params_changed = old_target != target
                                                || old_mask != mask
                                                || old_gw != gateway_ip;

                                            route.name = new_name;
                                            route.target = target;
                                            route.mask = mask;
                                            route.gateway = gateway_ip;
                                            route.adapter_guid =
                                                Some(selected_gw.adapter_guid.clone());
                                            route.adapter_name =
                                                Some(selected_gw.adapter_short_label(lang));

                                            if route.enabled && route_params_changed {
                                                route.status = RouteStatus::Verifying;
                                                route.retry_attempts = 1;
                                                route.next_retry_at = Some(
                                                    std::time::Instant::now()
                                                        + crate::config::ROUTE_RETRY_INTERVAL,
                                                );
                                                rebuild_task = Some((
                                                    old_target,
                                                    old_mask,
                                                    old_gw,
                                                    route.clone(),
                                                    selected_gw.ipv4_if_index,
                                                ));
                                            }
                                        }
                                        let _ = save_config(&state.config);
                                    }

                                    if let Some((old_t, old_m, old_g, new_route, if_idx)) =
                                        rebuild_task
                                    {
                                        thread::spawn(move || {
                                            let _ = delete_route(&old_t, &old_m, Some(&old_g));
                                            let _ = add_route(&new_route, Some(if_idx));
                                        });
                                    }

                                    self.editing_route_id = None;
                                    self.set_success(
                                        lang.t("路由配置已更新！", "Route configuration updated!")
                                            .to_string(),
                                    );
                                }
                            } else {
                                self.set_error(
                                    lang.t(
                                        "所选网卡当前仅有 IPv6 网关，无法承载 IPv4 静态路由",
                                        "Selected adapter only has an IPv6 gateway and cannot route IPv4 targets",
                                    )
                                    .to_string(),
                                );
                            }
                        } else {
                            self.set_error(
                                lang.t(
                                    "请先选择一个可用的出口网关",
                                    "Please select an available gateway adapter",
                                )
                                .to_string(),
                            );
                        }
                    }
                }
            }
        }

        // 仅在窗口可见且本帧未执行隐藏时请求 200ms 后重绘（保证网速/状态顺滑刷新）。
        // 若窗口已隐藏，绝不留下待处理的重绘请求（详见本函数开头的说明）。
        if !hiding_this_pass && window_visible.load(Ordering::Relaxed) {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
    }
}

/// 载入 Windows 系统自带的微软雅黑或宋体，解决 egui 中文乱码（方块）问题，完美保障显示正常。
pub fn setup_chinese_font(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    // 常用 Windows 中文字体系统路径
    let font_paths = [
        "C:\\Windows\\Fonts\\msyh.ttc",   // 微软雅黑
        "C:\\Windows\\Fonts\\msyh.ttf",   // 微软雅黑 (旧)
        "C:\\Windows\\Fonts\\simsun.ttc", // 宋体
        "C:\\Windows\\Fonts\\simsun.ttf", // 宋体 (旧)
    ];

    let mut loaded = false;
    for path in &font_paths {
        if let Ok(font_data) = std::fs::read(path) {
            fonts.font_data.insert(
                "chinese_font".to_owned(),
                egui::FontData::from_owned(font_data),
            );
            loaded = true;
            break;
        }
    }

    if loaded {
        // 设置为 Proportional 和 Monospace 字体族的首选
        if let Some(vec) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            vec.insert(0, "chinese_font".to_owned());
        }
        if let Some(vec) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
            vec.insert(0, "chinese_font".to_owned());
        }
        ctx.set_fonts(fonts);
    }
}

/// 辅助函数：当字符串过长时截断并以 "..." 结尾，防止 UI 被超长文本挤压变形。
fn truncate_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() > max_chars {
        s.chars().take(max_chars).collect::<String>() + "..."
    } else {
        s.to_string()
    }
}

/// 辅助函数：将 MB 流量智能转换为 MB 或 GB 单位，增强阅读体验。
fn format_traffic(mb: f64) -> String {
    if mb >= 1024.0 {
        format!("{:.2} GB", mb / 1024.0)
    } else {
        format!("{:.2} MB", mb)
    }
}
