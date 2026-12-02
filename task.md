# 项目整体描述 - Simpleroute (静态路由托盘管理工具)

`Simpleroute` 是一个专为 Windows 平台设计的静态路由托盘常驻管理工具，使用 Rust 语言编写，具备极低资源占用、高响应速度和出色的稳定性。该工具常驻于 Windows 任务栏右下角托盘，提供以下核心功能：

1. **静态路由管理**：支持多条路由的配置输入（目标IP、子网掩码、网关），可灵活开启/关闭。
2. **状态自动验证**：在路由启用 2 秒后自动通过系统路由表（`route print` 接口）验证路由是否真正生效。
3. **极简托盘交互**：提供直观的右键菜单，方便快速切换路由开关或打开管理主界面。
4. **稳定可靠**：自动以管理员权限运行，以确保 `route` 命令成功执行。

---

# 开发规范描述

1. **简洁至上**：恪守 KISS 原则，注重代码的可读性与可维护性，避免不必要的过度工程。
2. **第一性原理**：从底层核心机制出发解决问题，避免盲目依赖复杂的第三方依赖。
3. **输出规范**：
   - 所有的代码注释、状态信息、UI 文本均统一使用简体中文。
   - 所有与用户的回复、分析过程、方案与任务清单，统一使用中文。
   - 必须保持统一的编程风格。
4. **编码规范**：
   - 避免使用 PowerShell 直接修改包含中文的文件，除非明确指定了原始编码。
   - 优先使用 `write_to_file` 或 `replace_file_content`，这些工具在处理字符串和文件编码时更加健壮。
   - 统一使用 UTF-8 (无 BOM) 格式，以保持最佳的兼容性。
5. **系统权限与安全**：
   - Windows 下修改路由表必须要求管理员权限。必须通过 embedding manifest 配置，使得程序启动时自动请求 UAC 管理员权限。
   - 严格进行输入校验（如 IP、掩码、网关的格式合法性校验），严禁直接拼接未经校验的命令字符串，以杜绝命令注入风险。

---

# 开发任务清单 (Task List)

## Phase 1: 项目筹备与基础架构 [已完成]

- [x] 架构方案设计与方案确认（编写 `implementation_plan.md` 并提交用户确认） <!-- id: 0 -->
- [x] 初始化 `task.md` 任务跟踪文件 <!-- id: 1 -->

## Phase 2: 项目初始化与权限配置 [已完成]

- [x] 初始化 Cargo Rust 项目 <!-- id: 2 -->
- [x] 配置 Windows 资源文件和 Manifest，实现双击启动自动请求管理员权限（UAC requireAdministrator） <!-- id: 3 -->

## Phase 3: 路由控制核心模块开发 [已完成]

- [x] 实现静态路由参数校验模块（IP地址、子网掩码、网关合法性检查） <!-- id: 4 -->
- [x] 实现静态路由的底层系统调用接口（添加/删除） <!-- id: 5 -->
- [x] 实现路由状态验证接口（通过 IP Helper API 或解析 `route print` 校验路由是否生效，等待2秒） <!-- id: 6 -->

## Phase 4: 配置持久化模块开发 [已完成]

- [x] 实现 JSON 配置文件读写（使用 `serde` 与 `serde_json`），支持存储静态路由列表及流量报警阈值 <!-- id: 7 -->

## Phase 5: 托盘与 GUI 界面开发 [已完成]

- [x] 实现 Windows 系统托盘与右键菜单（支持快捷开关路由、打开主界面、重新检测网络等） <!-- id: 8 -->
- [x] 实现系统托盘的气泡弹窗通知功能（在流量超出报警阈值时触发气泡提醒） <!-- id: 8_1 -->
- [x] 实现网卡实时流量统计模块（周期性通过 Windows IP Helper API 读取主网卡流量） <!-- id: 9_1 -->
- [x] 实现极简的管理主界面（使用 `egui` 展示路由列表与开关、网卡实时流量、报警限值设置表单） <!-- id: 9 -->

## Phase 6: 联调与测试验证 [已完成]

- [x] 模块联调，验证托盘开关、主界面设置、网卡流量报警与气泡弹窗的联动逻辑 <!-- id: 10 -->
- [ ] 压力与稳定性测试（模拟休眠恢复、多路由频繁开关、网卡切换等） <!-- id: 11 -->

## Phase 7: 中文乱码修复与已有静态路由同步新需求 [已完成]

- [x] 实现 egui 中文字体注册模块，加载 Windows 系统微软雅黑等中文字体，彻底解决中文乱码问题 <!-- id: 12 -->
- [x] 实现已有静态路由扫描模块（解析 route print，精确识别出当前系统上手工配置的静态路由） <!-- id: 13 -->
- [x] 实现已有静态路由的 JSON 配置静默合并同步逻辑（在软件启动时同步并写回 config.json） <!-- id: 14 -->
- [x] 联调编译，验证新功能的正确性与视觉效果 <!-- id: 15 -->

## Phase 8: 用户自选网卡及默认显示无线网卡新需求 [已完成]

- [x] 扩展 JSON 配置文件结构 AppConfig，增加 selected_interface_name 网卡配置项 <!-- id: 16 -->
- [x] 升级 traffic 网卡流量读取模块，实现对网卡列表的扫描，以及过滤匹配特定网卡/默认无线网卡的流量获取功能 <!-- id: 17 -->
- [x] 升级 gui 界面，在网速仪表盘下方集成下拉菜单 (ComboBox)，支持用户自选网卡及保存 <!-- id: 18 -->
- [x] 联调与编译，完成无警告、无错误的最终构建，测试功能正常 <!-- id: 19 -->

## Phase 9: 自述文件规范重写 [已完成]

- [x] 在 task.md 中增加 Phase 9 的任务跟踪记录 <!-- id: 20 -->
- [x] 以英文重写 readme.md，包含完整的产品特性、开发架构、系统原理、编译构建与使用说明 <!-- id: 21 -->
- [x] 以中文重写 readme_chinese.md，内容与英文版严格对应，保持排版极富质感 <!-- id: 22 -->
- [x] 校验两个文档的排版链接正确性，确保最终交付无误 <!-- id: 23 -->

## Phase 10: 协议修正、中英多语言与 GitHub Actions 自动发布 [已完成]

- [x] 在 task.md 中创建 Phase 10 开发任务跟踪 <!-- id: 24 -->
- [x] 修正中英文自述文件中的 License 协议为 Apache-2.0 <!-- id: 25 -->
- [x] 新建 locale.rs 提供 Windows 默认 UI 语言原生识别及双语翻译器 <!-- id: 26 -->
- [x] 改造 config.rs，支持已有路由同步别名的多语言自适应 <!-- id: 27 -->
- [x] 改造 main.rs，支持系统托盘右键菜单、初始化视口及后台守护健康检测/报警气泡的多语言化 <!-- id: 28 -->
- [x] 改造 gui.rs，完成主界面全部文字、卡片、表单、提示信息和 ComboBox 标签的自适应翻译 <!-- id: 29 -->
- [x] 编写 .github/workflows/release.yml 实现 tag 触发的 Windows 平台 Actions 编译发布工作流 <!-- id: 30 -->
- [x] 编译测试验证，并在模拟英文环境下联调确保功能完美无缺 <!-- id: 31 -->

## Phase 11: 极简发布日志与 GitHub Actions 动态 Release 内容绑定 [已完成]

- [x] 升级 .github/workflows/release.yml，使其使用 body_path 指向 release.md 动态生成 Release 内容 <!-- id: 32 -->
- [x] 审查并微调 release.md，确保首次发布日志精简、严谨且高档 <!-- id: 33 -->

## Phase 12: 产品归属信息集成与 Logo 规格对接 [已完成]

- [x] 在 task.md 中创建 Phase 12 任务清单跟踪 <!-- id: 34 -->
- [x] 升级 main.rs，将主窗口高度扩展至 550.0 像素，为底部版权腾出优雅空间 <!-- id: 35 -->
- [x] 升级 gui.rs，在主面板最底部新增中英自适应的御风科技归属权、官网跳转链接与联系邮箱 <!-- id: 36 -->
- [x] 升级 readme.md、readme_chinese.md 及 release.md 底部追加版权归属脚注 <!-- id: 37 -->
- [x] 提供完整的 Logo 图片规格列表与未来代码二阶段集成改造指南 <!-- id: 38 -->

## Phase 13: 全套专属品牌 Logo 集成开发与部署 [已完成]

- [x] 在 task.md 中创建 Phase 13 任务清单跟踪 <!-- id: 39 -->
- [x] 升级 Cargo.toml，引入极轻量官方 png 解压库依赖 <!-- id: 40 -->
- [x] 升级 app.rc，注入 1 ICON "src/img/logo.ico" 实现 EXE 的系统图标替换 <!-- id: 41 -->
- [x] 升级 main.rs，解码并载入 logo32.png 替代原算法生成的托盘蓝色圆圈图标 <!-- id: 42 -->
- [x] 升级 main.rs，解析 logo64.png 并配置主视口图标 .with_icon(window_icon) <!-- id: 43 -->
- [x] 编译测试验证，确保最终生成的 simpleroute.exe 图标及界面品牌完全定制化且运行正常 <!-- id: 44 -->

## Phase 14: 超长网卡名布局错位与控制台黑框消除优化 [已完成]

- [x] 在 task.md 中创建 Phase 14 任务清单跟踪 <!-- id: 45 -->
- [x] 升级 main.rs，添加 #![cfg_attr(not(debug_assertions), windows_subsystem = "windows")] 属性以彻底消除 Windows 运行时的黑色控制台窗口 <!-- id: 46 -->
- [x] 升级 gui.rs，设计超长字符串截断工具函数，并应用在网卡选择 ComboBox 显示文本中，彻底防止界面被长网卡名撑开错位 <!-- id: 47 -->
- [x] 编译测试验证，确保 Release 版本下无黑框弹出且长网卡名下界面排版规整精致 <!-- id: 48 -->

## Phase 15: 彻底消除控制台黑框与超长网卡名UI完美适配 [已完成]

- [x] 在 task.md 中创建 Phase 15 任务清单跟踪 <!-- id: 49 -->
- [x] 升级 main.rs，将属性宏 `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]` 替换为无条件 `#![windows_subsystem = "windows"]`，彻底在任何编译模式下消除命令行黑框 <!-- id: 50 -->
- [x] 升级 gui.rs，优化默认网卡文本前缀（引入极简图标，缩短中英前缀），并将 ComboBox 的选中文字截断长度从 `24` 调整为 `16`，从根本上防止 UI 挤压变形 <!-- id: 51 -->
- [x] 编译测试验证，确保不论是调试还是正式发布，窗口无黑框且排版在超长网卡名下完美规整 <!-- id: 52 -->

## Phase 16: Mbps速率转换、流量历史对比、无边框及公司Logo Header集成 [已完成]

- [x] 在 task.md 中创建 Phase 16 任务清单跟踪 <!-- id: 53 -->
- [x] 升级 config.rs，在 AppConfig 中增加 today_traffic_mb, yesterday_traffic_mb, last_traffic_date 持久化字段，支持 serde(default) 向后兼容 <!-- id: 54 -->
- [x] 升级 main.rs，隐藏 Windows 默认标题栏头部，调整视口高度到 570px，并在后台监控线程中实现今日流量每秒累加与跨天平滑更替以及 Mbps 报警阈值校验 <!-- id: 55 -->
- [x] 升级 gui.rs，载入并缓存公司 logo32.png 图像纹理，替换顶部 Emoji 图标为公司 Logo 纹理，实现无边框自定义 Header 与可平滑拖动视口，将前台所有速度单位由 MB/s 转换为 Mbps，并在最底部新增昨日今日总流量对比百分比（正红负绿） <!-- id: 56 -->
- [x] 编译测试验证，确保功能流畅、跨天正常，无边框拖动及 UI 视觉极其 premium 完美 <!-- id: 57 -->

## Phase 17: 无边框标题栏平滑拖拽与交互优化

- [x] 在 task.md 中创建 Phase 17 任务清单跟踪 <!-- id: 58 -->
- [x] 升级 gui.rs 中的自定义标题栏拖拽交互，剔除右侧操作按钮区并使用专属 Sense::drag 触发 StartDrag 拖动 <!-- id: 59 -->
- [x] 编译测试验证，确保主窗体拖拽如丝般顺滑，且最小化/关闭按钮操作完全灵敏正常 <!-- id: 60 -->

## Phase 18: 系统托盘右键菜单响应修复与反馈升级

- [x] 在 task.md 中创建 Phase 18 任务清单跟踪 <!-- id: 61 -->
- [x] 升级 gui.rs，在主线程 update 函数中注入对托盘双击与菜单事件的轮询拦截逻辑，直接操控窗口行为 <!-- id: 62 -->
- [x] 升级 main.rs，清除原本在后台子线程中不生效的托盘事件监听机制，杜绝资源竞争 <!-- id: 63 -->
- [x] 编译测试验证，确保双击托盘、右键菜单点击完美响应，且添加重检命令的精美 UI 双语弹窗提示 <!-- id: 64 -->

## Phase 19: 托盘生命周期主线程托管与后台强行唤醒重构

- [x] 在 task.md 中创建 Phase 19 任务清单跟踪 <!-- id: 65 -->
- [x] 升级 gui.rs，使 SimplerouteApp 结构体托管持有 TrayIcon 的生命周期，并彻底移除前台失效的 try_recv 轮询以回归极简 <!-- id: 67 -->
- [x] 升级 main.rs，在 run_native 闭包（主线程）中安全构建系统托盘，并在后台事件监听中加入 ctx.request_repaint() 强唤醒源，强行击穿隐藏挂起 <!-- id: 66 -->
- [x] 静态编译与运行联调测试，彻底验证完全隐藏（Visible(false)）下，双击、右键与退出 100% 实时响应 <!-- id: 68 -->

## Phase 20: 移除最小化按钮与托盘流量动态悬浮提示 [已完成]

- [x] 在 task.md 中创建 Phase 20 任务清单跟踪 <!-- id: 69 -->
- [x] 升级 gui.rs 中的自定义标题栏，去掉最小化按钮并微调拖拽响应区 <!-- id: 70 -->
- [x] 升级 gui.rs，在 SimplerouteApp 中实现系统托盘悬浮提示的动态更新 <!-- id: 71 -->
- [x] 编译测试验证，确保功能正常运行 <!-- id: 72 -->

## Phase 21: 默认无感后台静默启动 [已完成]

- [x] 在 task.md 中创建 Phase 21 任务清单跟踪 <!-- id: 73 -->
- [x] 升级 main.rs，使主视口启动时默认处于隐藏状态（with_visible(false)） <!-- id: 74 -->
- [x] 升级 main.rs 托盘监听逻辑，在显示事件触发时加入防御性句柄缓存逻辑，确保百分之百强行拉起成功 <!-- id: 75 -->
- [x] 编译测试验证，确认成功达成静默启动与托盘交互 <!-- id: 76 -->

## Phase 22: 自定义关闭按钮尺寸与交互感应热区升级 [已完成]

- [x] 在 task.md 中创建 Phase 22 任务清单跟踪 <!-- id: 77 -->
- [x] 升级 gui.rs 自定义标题栏，放大关闭按钮字体字号并注入 min_size 交互感应热区 <!-- id: 78 -->
- [x] 升级 gui.rs 自定义标题栏，将右侧非拖拽忽略区从 30 像素扩宽为 36 像素，避免冲突 <!-- id: 79 -->
- [x] 编译测试验证，确保点击响应极为顺滑且编译无误 <!-- id: 80 -->

## Phase 23: 托盘悬浮提示精简与单行显示适配 [已完成]

- [x] 在 task.md 中创建 Phase 23 任务清单跟踪 <!-- id: 81 -->
- [x] 升级 gui.rs 流量提示逻辑，精简百分比格式为整数，压缩中英文托盘提示字数至单行阈值内 <!-- id: 82 -->
- [x] 编译测试验证，确认单行显示正常运行 <!-- id: 83 -->

## Phase 24: 第一帧强制静默隐藏启动优化 [已完成]

- [x] 在 task.md 中创建 Phase 24 任务清单跟踪 <!-- id: 84 -->
- [x] 升级 gui.rs 中的 SimplerouteApp 增加 first_frame_hidden 字段，在第一帧渲染时强制 Visible(false) 确保完全隐藏 <!-- id: 85 -->
- [x] 编译测试验证，确认完美达成启动静默无感 <!-- id: 86 -->

## Phase 25: UAC 发布者未知与数字签名科普及产品版权资源完善 [已完成]

- [x] 在 task.md 中创建 Phase 25 任务清单跟踪 <!-- id: 87 -->
- [x] 升级 app.rc，利用 `#pragma code_page(65001)` 注入带中文的 `VS_VERSION_INFO` 资源（公司、版权、文件描述等元数据） <!-- id: 88 -->
- [x] 编译测试验证，确保编译无任何乱码或错误，并在 exe 的右键属性详细信息中呈现完美的版权和公司信息 <!-- id: 89 -->

## Phase 26: 长时间运行后 CPU 暴涨（100% 单核空转）根因定位与修复

### 现象

托盘常驻（主窗口隐藏）运行一段时间后 CPU 占用飙升至占满一个核，任务管理器可见 `simpleroute.exe` 长期 90%~100%，导致无法长时间开启。

### 实测定位（`test/app_probe` 非管理员构建 + 逐项开关）

- 隐藏状态下，**只要存在一个到期/待处理的重绘请求**（`update()` 里的 `request_repaint_after(200ms)`，或监控线程的 `ctx.request_repaint()`），winit 事件循环就会 100% 空转：实测 6.2s CPU / 7s 墙钟；去掉两处请求后同一场景为 0.34s / 7s。
- 空转的是主线程（winit `Winit Thread Event Target` 窗口所属线程），期间 `update()` 完全不再被调用（帧数恒为 0），`ViewportCommand` 也不再生效。
- 机制（源码核对）：`eframe 0.29` 的 `check_redraw_requests()` 在重绘到期时把 `ControlFlow` 设为 `Poll` 并 `window.request_redraw()`；Windows **不会给隐藏窗口送 WM_PAINT**（winit 的 `RedrawWindow(RDW_INTERNALPAINT)` 无反应），于是 `Poll` 永不复位 → 忙等。eframe 0.33 同样如此（未修复）。
- 另一触发点：`ViewportCommand::Visible(false)` / 隐藏动作会引发 winit 的 `Moved`/`Resized` 事件，`egui-winit` 对其返回 `repaint: true` → eframe 立刻安排一次“到期重绘” → 同样落入 Poll 空转。
- 附带实测：旧的路由检测每次 `route print -4` = **255~330ms 墙钟 / 65~95ms CPU**（进程创建 + 管道线程 + 全表枚举），每秒每条启用路由一次；`GetIpForwardTable2` 同样判定 = **0.05ms**（约 5000 倍）。

### 修复

- [x] 在 task.md 中创建 Phase 26 任务清单与根因记录 <!-- id: 90 -->
- [x] gui.rs：`SharedState` 新增 `window_visible` 标志；`request_repaint_after(200ms)` 移到 `update()` 末尾并仅在「窗口应可见且本帧未执行隐藏」时调用 <!-- id: 91 -->
- [x] main.rs：监控线程仅在 `window_visible` 为真时 `ctx.request_repaint()`，隐藏期间绝不留下待处理重绘请求 <!-- id: 92 -->
- [x] main.rs/gui.rs：隐藏语义由 `ViewportCommand::Visible(false)` 改为「移出屏幕（`SetWindowPos(-20000,-20000)`）但保持 WS_VISIBLE」，彻底避开 Windows 隐藏窗口不送 WM_PAINT 的死区；启动同样改为屏幕外可见 + `with_taskbar(false)` 静默启动；显示时原位还原 <!-- id: 93 -->
- [x] route_manager.rs：`check_route_active` 由 `route print -4` 子进程解析改为 `GetIpForwardTable2` 内核路由表只读查询（含掩码→前缀长度换算），Cargo.toml 补 `Win32_Networking_WinSock`/`Win32_NetworkManagement_Ndis` 特性 <!-- id: 94 -->
- [x] 编译通过（0 warning），并用 `test/app_probe`（非管理员、隔离 APPDATA）验证：隐藏常驻 5 次 × 8s 全部 0.36~0.45s CPU（修复前 6.2s/7s），120s 长跑采样稳定在 0.1%~0.2% 单核，线程/句柄数平稳无泄漏 <!-- id: 95 -->
- [x] 新增回归守卫 `test/verify_no_cpu_spin.ps1`：自动同步 src、构建探针、多次采样断言隐藏常驻 CPU 不越界 <!-- id: 96 -->

## Phase 27: 掉线重试策略（10 分钟 ×3 后放弃）与报警值确认键

### 需求

1. 路由掉线后每 10 分钟重试一次，3 次后仍未成功则放弃自动重试。
2. 报警值输入框右侧增加确认键。

### 实现

- [x] `config.rs`：新增 `ROUTE_RETRY_INTERVAL`(10 分钟) / `ROUTE_MAX_ATTEMPTS`(3) 常量；`RouteItem` 增加
      `retry_attempts` / `next_retry_at`（均 `#[serde(skip)]`，不落盘、重启重置）与 `reset_retry_state()` <!-- id: 97 -->
- [x] `main.rs` 监控线程：把路由自检改为显式状态机 —— 掉线即刻下发第 1 次 → 仍无效则每 10 分钟再下发
      （第 2、3 次）→ 第 3 次后再等 1 个周期（10 分钟）仍无效则置 `Failed("已自动重试 3 次仍无法恢复，已停止自动重试")`
      并弹出一次系统通知，之后不再自动重试（等用户手动开关或托盘“重新检测网络”） <!-- id: 98 -->
- [x] `main.rs`：启动重载 / 托盘“重新检测网络”都会重置重试计数（视为新的一轮恢复）；
      删除 `verify_route_async`（旧的 2 秒延时验证会把状态直接写成 `Failed`，与重试机制冲突） <!-- id: 99 -->
- [x] `gui.rs`：开关路由的路径改为“置 Verifying + 记第 1 次尝试”，验证与重试全部交给监控线程，避免两处状态机打架 <!-- id: 100 -->
- [x] `gui.rs`：报警值输入框绑定持久化的 `alarm_limit_input`（不再每帧重建字符串），右侧新增“确认”按钮，
      回车同样生效；仅确认时校验（>0 有限数）并写盘，非法输入给出错误提示 <!-- id: 101 -->
- [x] 验证：把 `ROUTE_RETRY_INTERVAL` 临时改为 3 秒跑同构探针，日志确认尝试节奏 0s→3s→6s→放弃（attempts 1→2→3→Failed），
      恢复真实常量后回归守卫 `test/verify_no_cpu_spin.ps1` 仍 3/3 PASS <!-- id: 102 -->

## Phase 28: 放弃自动重试后自动关闭路由开关

### 需求

路由重试 3 次仍不成功时，面板里的启动开关要变成关闭状态，用户可以手动开启开始新一轮重试。

### 实现与验证

- [x] `main.rs` 放弃分支：置 `Failed("已自动重试 3 次仍无法恢复，已停止自动重试并关闭开关")` 的同时把
      `route.enabled = false`（落盘），界面开关自动变为关闭；放弃通知文案同步补充“已关闭开关，可手动重新开启” <!-- id: 103 -->
- [x] `main.rs` 已关闭路由分支：不再是“无条件置 Inactive”，改为保留 `Failed(_)` 状态（否则放弃原因会被立刻抹掉），
      其余状态仍归位为未启用，并清空重试计数 <!-- id: 104 -->
- [x] 手动开新一轮：面板把开关打开 → 置 Verifying + 记第 1 次尝试 → 监控线程按 10 分钟 ×3 的节奏重跑；
      托盘“重新检测网络”只对仍处于开启状态的路由生效（放弃后的路由需手动开启） <!-- id: 105 -->
- [x] 验证（加速探针，间隔临时改 3 秒）：t=0/3/6s 分别下发第 1/2/3 次 → t=9s 状态变 Failed 且 `enabled=false`，
      之后持续保持 `enabled=false` + Failed 原因不被覆盖；落盘 config.json 中该路由 `"enabled": false`；
      恢复真实常量后 CPU 回归守卫仍 3/3 PASS <!-- id: 106 -->

## Phase 29: 自动识别本机网关、默认出口配置、CIDR 下拉选路与动态 IP 刷新联动

### 需求

1. 自动识别本机活跃网卡及其默认网关（有 IPv4 优先显示，无 IPv4 时回退显示 IPv6）。
2. 支持配置默认情况网络从哪个网关走（通过调整接口跃点数 Metric，保留备用网卡热备，并提供“恢复系统自动”选项）。
3. 支持输入单个 IP（如 `123.0.0.1/32`）或网段（如 `123.0.0.0/24`），网关无需手输，通过下拉选择（如 `无线局域网适配器 WLAN：10.33.144.70`）。
4. 动态获取 IP 场景下，启动、每次打开界面、点击“刷新地址”按钮以及后台巡检时自动抓取最新网关并联动同步。

### 实现与验证

- [x] 新增 `src/gateway.rs`：基于 Win32 `GetAdaptersAddresses` 识别本机活跃网卡与网关，实现 `无线局域网适配器 WLAN：10.33.144.70` 格式化（IPv4 优先、IPv6 兜底），以及基于 `GetIpInterfaceEntry`/`SetIpInterfaceEntry` 的默认出口跃点数（Metric）管理与当前生效默认出口探测 <!-- id: 107 -->
- [x] 扩展 `src/route_manager.rs`：新增 `parse_cidr_v4`（支持单主机/网段与自动归一化，拦截 `0.0.0.0/0`）与 `format_cidr`；升级 `add_route` 支持附带 `IF <if_index>`；升级 `delete_route` 为按目标 + 掩码 + 网关精确删除 <!-- id: 108 -->
- [x] 升级 `src/config.rs`：`RouteItem` 增加 `adapter_guid` / `adapter_name`（向下兼容老配置），`AppConfig` 增加 `default_gateway_adapter_guid` <!-- id: 109 -->
- [x] 升级 `src/main.rs`：实现统一刷新同步函数 `refresh_gateways_and_sync`，在启动、托盘开窗/双击、手动刷新以及后台每 5 秒巡检联动中自动检测动态网关变更、重建静态路由并维护默认出口优先级 <!-- id: 110 -->
- [x] 升级 `src/gui.rs`：新增「默认出口网关」卡片与 `🔄 刷新地址` 按钮；静态路由表单升级为 CIDR 输入 + 网卡网关下拉选择；按 `(target, mask)` 查重；流量卡片复用缓存网卡列表消除每帧系统调用 <!-- id: 111 -->
- [x] 验证：已通过 `cargo fmt --all -- --check` 与 `cargo check --tests`（零错误零警告） <!-- id: 112 -->

## Phase 30: 过滤无网关网卡、失效网关禁用开关提示与已有路由编辑弹窗

### 需求
1. 网卡下拉列表仅显示存在默认网关的真实活跃网卡，过滤无网关及虚拟/过滤驱动网卡。
2. 若路由配置的网关当前在系统中不存在，开关始终保持无法开启的状态，鼠标移到开关上显示原因提示。
3. 支持编辑已存在的静态路由配置（别名、目标 CIDR、以及与新建一致的网关下拉选择）。

### 实现与验证
- [x] `src/traffic.rs` & `src/main.rs`：`list_network_interfaces` 改为按带网关适配器的 `LUID` 精确过滤，彻底剔除无网关网卡及 NDIS/WFP/QoS 过滤驱动；默认流量统计优先从带网关网卡中选取 <!-- id: 113 -->
- [x] `src/main.rs` & `src/gui.rs`：新增 `is_route_gateway_available` 与 `custom_toggle_ui_enabled`；当配置网关不存在时自动保持关闭且开关置灰禁用，鼠标悬停开关给出中文/英文提示 <!-- id: 114 -->
- [x] `src/gui.rs`：静态路由列表新增 `✏` 编辑按钮，点击弹出居中编辑窗口，支持修改别名、目标 CIDR 与下拉选择出口网关；若路由当前已启用且参数有变更，自动先删旧路由再按新网关重建 <!-- id: 115 -->
- [x] 验证：已通过 `cargo fmt --all -- --check` 与 `cargo check --tests`（零错误零警告） <!-- id: 116 -->
