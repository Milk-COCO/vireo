use winit::window::{Cursor, Fullscreen, Icon, WindowLevel};

use crate::dpi::{Pp, dp};

/// 抗锯齿模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AntiAliasing {
    None,
    /// 多重采样：per-pixel 着色，硬件解析采样点覆盖。
    Msaa {
        samples: u32,
        alpha_to_coverage: bool,
    },
    /// 逐采样点着色：目标按 `samples` 个采样点分配，片元着色器**每个采样点各跑一遍**
    /// （`local_pos` 用 `@interpolate(linear, sample)`），最后由硬件 resolve 求平均。
    ///
    /// 超采样的是 **SDF 几何覆盖度**（每个采样点算一次距离场）。**不超采样**的是：
    /// 纹理采样（`uv` 仍逐像素插值，N 个采样点拿到同一个值）与屏空间后处理
    /// （blur / bloom 等仍按像素分辨率）。要全要素超采样只能离屏 2× 渲染再缩采样。
    ///
    /// 命名：规范术语是 sample shading（Vulkan `sampleShadingEnable`）；业界常称
    /// SSAA / SGSSAA，但 SGSSAA 还包含「对纹理做稀疏网格超采样」，本档不具备。
    ///
    /// 对 SDF 形状这是唯一有效的硬件 AA 档——形状画成整像素四边形，MSAA 的采样点
    /// 覆盖率对它不起作用；只有几何光栅化（`clear_sdf_feather()`）路径上 MSAA 才有
    /// 覆盖率收益。自定义 shape VS 在本档仍按像素求值（引擎统一用 `(linear)`）。
    PerSample {
        samples: u32,
        alpha_to_coverage: bool,
    },
}

impl AntiAliasing {
    pub fn sample_count(&self) -> u32 {
        match self {
            AntiAliasing::None => 1,
            AntiAliasing::Msaa { samples, .. } | AntiAliasing::PerSample { samples, .. } => {
                *samples
            }
        }
    }

    pub fn alpha_to_coverage(&self) -> bool {
        match self {
            AntiAliasing::None => false,
            AntiAliasing::Msaa {
                alpha_to_coverage, ..
            }
            | AntiAliasing::PerSample {
                alpha_to_coverage, ..
            } => *alpha_to_coverage,
        }
    }

    pub fn is_per_sample(&self) -> bool {
        matches!(self, AntiAliasing::PerSample { .. })
    }
}

/// 窗口边框样式（跨平台统一枚举；平台差异见各变体注释）。
///
/// 取代两个独立布尔（`titlebar`/`border`）——布尔自由组合会产生「合法但无效」
/// 的状态（如 `titlebar(true) + border(false)`），枚举让每个值都有明确语义。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FrameStyle {
    /// 完整系统标题栏 + 边框（默认）。
    #[default]
    Normal,
    /// 无标题栏、无边框：客户区 == 窗口矩形（旧 frameless）。
    /// ## Platform-specific
    /// - **Windows**：客户区 = 整个窗口矩形，无系统 resize 热区（可配合
    ///   自定义 `drag_window`/`drag_resize_window` 手势）。
    /// - 其它平台：等价 winit `set_decorations(false)`，标题栏与边框一起移除；
    ///   `resizable(true)` 仍保留系统缩放。
    Frameless,
    /// 无标题栏但保留系统 resize 边框（= Electron `titleBarStyle: 'hidden'`）。
    /// ## Platform-specific
    /// - **Windows**：唯一真正「只去标题栏」的模式——保留 `WS_SIZEBOX` +
    ///   `WM_NCCALCSIZE` 非客户区 insets（约 8px），系统默认边缘 hit-test
    ///   自动接管缩放热区。
    /// - **macOS**：隐藏标题栏文本 + 透明标题栏 + 内容区延伸到红绿灯下，
    ///   红绿灯保留并由系统自动接管（`with_title_hidden` +
    ///   `with_titlebar_transparent` + `with_fullsize_content_view` =
    ///   Electron `titleBarStyle: 'hidden'`）。
    ///   **注意**：winit 0.30 的 `with_titlebar_hidden` 实现为 `Borderless`
    ///   （红绿灯/边框全部消失），与 `Frameless` 等效，**不是**本变体想要的
    ///   语义——故此处用 `with_title_hidden`（只藏文本、保留红绿灯）。
    /// - **其它平台：与 [`FrameStyle::Frameless`] 行为相同**（winit 无法只去
    ///   标题栏，边框随装饰整体移除）。
    HiddenTitlebar,
}

impl FrameStyle {
    /// 是否保留系统装饰整体（winit `set_decorations` 参数）。
    /// - Windows / 其它平台：`Normal` 才保留；`Frameless`/`HiddenTitlebar`
    ///   都整体去装饰（winit 无法只去标题栏）。
    /// - **macOS**：`HiddenTitlebar` **保留**装饰（红绿灯按钮），配合原生
    ///   `with_title_hidden` + `with_titlebar_transparent` +
    ///   `with_fullsize_content_view` 实现 Electron `titleBarStyle: 'hidden'`
    ///   （`with_titlebar_hidden` 在 winit 0.30 实为 `Borderless`，不采用）。
    pub(crate) fn decorated(self) -> bool {
        #[cfg(target_os = "macos")]
        {
            matches!(self, FrameStyle::Normal | FrameStyle::HiddenTitlebar)
        }
        #[cfg(not(target_os = "macos"))]
        {
            matches!(self, FrameStyle::Normal)
        }
    }

    /// 是否绘制系统标题栏（仅 `Normal`）。
    pub(crate) fn has_titlebar(self) -> bool {
        matches!(self, FrameStyle::Normal)
    }

    /// 是否保留系统 resize 边框（除 `Frameless` 外均保留）。
    pub(crate) fn has_border(self) -> bool {
        !matches!(self, FrameStyle::Frameless)
    }
}

/// 把 AA 的 sample_count snap 到 `supported` 中 ≤ 请求的最大项。
/// 不可用 `min(req, max)`：列表可能是 `[1,4]`（无 2/8），硬截到 8 仍会在 pipeline 创建时 panic。
pub(crate) fn clamp_aa(aa: AntiAliasing, supported: &[u32]) -> AntiAliasing {
    let snap = |req: u32| -> u32 {
        let req = req.max(1);
        supported
            .iter()
            .copied()
            .filter(|&c| c <= req)
            .max()
            .unwrap_or(1)
    };
    match aa {
        AntiAliasing::None => AntiAliasing::None,
        AntiAliasing::Msaa {
            samples,
            alpha_to_coverage,
        } => AntiAliasing::Msaa {
            samples: snap(samples),
            alpha_to_coverage,
        },
        AntiAliasing::PerSample {
            samples,
            alpha_to_coverage,
        } => AntiAliasing::PerSample {
            samples: snap(samples),
            alpha_to_coverage,
        },
    }
}

/// `winit::raw_window_handle::RawWindowHandle` 的 Send+Sync 包装（`RawWindowHandle` 本身
/// 未实现 Send/Sync，但内部只是平台原生指针/整数句柄，跨线程 Move 安全——与 winit 的
/// `SendSyncRawWindowHandle` 相同策略）。
#[derive(Clone, Copy, Debug)]
pub struct SendRawWindowHandle(pub winit::raw_window_handle::RawWindowHandle);
unsafe impl Send for SendRawWindowHandle {}
unsafe impl Sync for SendRawWindowHandle {}

/// 窗口创建参数。
///
/// **平台注意**：Android 上真正决定窗口形态的若干属性（朝向、`configChanges`、
/// `windowSoftInputMode`、挖孔模式）是 **APK 构建期的 manifest 条目**，winit 的
/// `WindowAttributes` 在 Android 上基本全部忽略，运行期改 `Window.setAttributes`
/// 也不会触发 WM 重算边框（实测改挖孔模式无效、窗口仍被 letterbox）。
/// vireo 无法注入 manifest —— 清单与参考配置见
/// ``crate::platform::android`` 模块文档的「建窗期属性」一节。
pub struct WindowDesc {
    pub title: String,
    /// 初始客户区尺寸（每轴意图 [`Pp`]：`Dp` = vireo 逻辑像素，`Px` = 物理像素）。
    /// 在 `create_attrs` 时才结合最终 `dpi_override` 换算为 winit `Size`。
    /// [`WindowDesc::new`] 与 [`WindowDesc::size`] 的裸数值按意图解释。
    pub size: (Pp, Pp),
    /// vireo 层自定义 dpi 覆盖：`Some(v)` = **vireo 全自持像素**（vireo 逻辑为源真相，
    /// 物理 = vireo 逻辑 × v，窗口对 OS 的系统 DPI 缩放被忽略）；`None`（默认）=
    /// vireo 逻辑即 winit 逻辑（OS 系统 DPI 正常参与）。见 [`WindowDesc::dpi_override`]。
    pub dpi_override: Option<f64>,
    pub min_size: Option<(Pp, Pp)>,
    pub max_size: Option<(Pp, Pp)>,
    pub position: Option<(Pp, Pp)>,
    /// 父窗口句柄（rwh_06，Windows/X11 子窗口）。`None` = 顶层窗口。
    pub parent_window: Option<SendRawWindowHandle>,
    /// ⚠️ **Android 上被 winit 忽略**，本字段只是记下来然后丢弃
    /// （无报错、无告警）。见 [`WindowDesc::resizable`]。
    pub resizable: bool,
    /// ⚠️ **Android 上被 winit 忽略**。见 [`WindowDesc::fullscreen`]。
    pub fullscreen: Option<Fullscreen>,
    /// ⚠️ **Android 上被 winit 忽略**。见 [`WindowDesc::maximized`]。
    pub maximized: bool,
    /// 建窗期是否可见。默认 `true`。
    ///
    /// ## Platform-specific
    ///
    /// - **Android：半生效。** winit Android 后端会忽略 `WindowAttributes::with_visible`，
    ///   所以本字段只能表达「建窗后要不要立刻 show」这一层；「建窗时先藏起来」
    ///   由 [`preparable`](Self::preparable) 负责（见下）。
    /// - Linux/Wayland 上合成器可以拒绝可见性请求。
    pub visible: bool,
    /// 创建时先隐藏，首帧渲染完成后再显示（`visible=true` 时）。默认 `true`——
    /// winit 建窗是先以默认尺寸+边框显示、再改尺寸/去边框，`preparable` 让窗口
    /// 第一次出现即「正确尺寸 + 无边框 + 已渲染内容」，消除 4 阶段闪烁。
    /// 设 `false` 回到旧行为（创建即显示，可能短暂闪烁）。
    ///
    /// ⚠️ 若窗口始终为 0×0 或立即关闭（命中 zero-size / closing / device-lost
    /// 早退分支），`maybe_show_prepared_window` 不会被调用，窗口将**保持隐藏而永不显示**。
    ///
    /// ## Platform-specific
    ///
    /// - **Android：意义有限。** 由于 winit Android 后端忽略 `with_visible`，
    ///   这里「先隐藏」拿不到真正的隐藏效果；实际起作用的是「首帧后再
    ///   `set_visible(true)`」。`GameActivity` 本身在创建后很快就会上屏，
    ///   所以 Android 上 `preparable` 基本等于「不做任何事」。
    ///   真正的消除闪烁手段是 manifest/theme 配好（见 `examples/android/`）。
    pub preparable: bool,
    /// 窗口透明：client 区域的 alpha 参与桌面合成。默认 `false`。
    ///
    /// - 建窗时决定 surface 的合成模式（见 `composite_alpha_mode`）：透明窗口优先
    ///   [`wgpu::CompositeAlphaMode::PreMultiplied`]，不支持时依次退到后乘 / 继承模式。
    /// - **清屏色要传预乘值**：`win.draw(Color::new(r * a, g * a, b * a, a), ..)`，
    ///   否则半透明区域会偏亮（[`Color::premultiplied`] 就是做这件事的）。
    /// - 运行时 `VireoWindow::set_transparent` 只切平台窗口标志，surface 的 alpha
    ///   模式在创建时已确定 —— 要可靠的半透明，请在 `WindowDesc` 里就设 `true`。
    ///
    /// ## Windows：DX12 需要 DirectComposition
    ///
    /// 普通 HWND 的 DX12 surface 在 wgpu 里只提供 `Opaque`，DWM 会忽略 alpha。要拿
    /// 逐像素透明，走 DX12 的组合交换链（wgpu 自带，内部建 DComp visual）：
    ///
    /// ```ignore
    /// #[vireo::main(descriptor = {
    ///     let mut d = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    ///     d.backends = wgpu::Backends::DX12;
    ///     d.backend_options.dx12.presentation_system =
    ///         wgpu::Dx12SwapchainKind::DxgiFromVisual;
    ///     d
    /// })]
    /// ```
    ///
    /// 等价的环境变量是 `WGPU_DX12_PRESENTATION_SYSTEM=visual`（必须同时选中 DX12 后端）。
    /// 该路径下 surface 会提供 `PreMultiplied`，透明正常合成；代价是 **RenderDoc 抓不到帧**。
    /// Vulkan 是否支持取决于驱动的 `VkSurfaceCapabilitiesKHR.supportedCompositeAlpha`。
    ///
    /// ## Platform-specific
    /// - 运行期切换：X11 仅构建期可设；Web / iOS / Android 不支持。
    /// - Windows 上自绘阴影/圆角请配合 SDF（见 `platform::windows` 模块文档）。
    pub transparent: bool,
    /// 窗口边框样式（标题栏 + resize 边框的组合语义）。默认 [`FrameStyle::Normal`]。
    ///
    /// 见 [`FrameStyle`] 各变体文档；`HiddenTitlebar` 仅在 Windows 上与
    /// `Frameless` 有实际差别（其它平台都退化为整体去装饰）。
    pub frame_style: FrameStyle,
    pub window_level: WindowLevel,
    pub window_icon: Option<Icon>,
    pub theme: Option<winit::window::Theme>,
    pub resize_increments: Option<(Pp, Pp)>,
    pub content_protected: bool,
    pub active: bool,
    pub cursor: Cursor,
    pub enabled_buttons: winit::window::WindowButtons,
    pub blur: bool,
    pub present_mode: wgpu::PresentMode,
    pub anti_aliasing: AntiAliasing,
    /// 本窗口帧率上限（`None` = 不限制）。
    ///
    /// 默认 [`DEFAULT_MAX_FPS`]；运行期仍可用
    /// [`crate::window::VireoWindow::set_max_fps`] 调整。拖动 resize 期间若
    /// [`Self::drag_cap`] 开启，上限会被临时压到显示器刷新率（防空转）。
    pub max_fps: Option<u32>,
    /// 空闲自动降频：画面没上屏时的帧率上限（默认 `Some(DEFAULT_IDLE_FPS)` = 30）。
    ///
    /// 仅在 [`Self::max_fps`] 为 `None` 且本窗口"没上屏"时生效；`None` 关闭该行为
    /// （回到"不限制就全速空转"）。运行期见 [`crate::window::VireoWindow::set_idle_cap`]。
    pub idle_cap: Option<u32>,
    /// 拖动 resize 期间是否把帧率压到显示器刷新率（默认 `true`）。
    ///
    /// Windows 上拖动窗口时 `acquire` 会失去 vsync 节流，不压就会全速空转
    /// （拖动更卡、更烫）。关掉即"拖动期也按 [`Self::max_fps`] 跑"。
    pub drag_cap: bool,
    /// 期望最大在途帧（`SurfaceConfiguration::desired_maximum_frame_latency`）。
    /// DX12 下 swapchain buffer 数 = latency + 1：默认 2 → 3 buffer（CPU 可超前
    /// 2 帧，无 vsync 时峰值更高）；设 1 → 2 buffer（在途封顶 1，vsync 拖动时
    /// camera 时差更小）。可在创建后经 [`crate::window::VireoWindow::set_frame_latency`] 运行时调整。
    pub frame_latency: u32,
}

/// 未显式配置时的默认帧率上限（窗口绘制 + 线程 tick 共用）。
///
/// 取 240 而不是 `None`：不限制会让空闲/后台场景全速空转（笔记本上直接烫手）。
pub const DEFAULT_MAX_FPS: u32 = 240;

/// 空闲自动降频的默认值（`None` = 不降频）。
///
/// 只在**画面没上屏**时生效（`Occluded` / 最小化 / 0×0 / surface stale / acquire 超时），
/// **不**看是否聚焦、也不看 vsync 是否在钳制——用户主动关掉 vsync 的前台场景不该被降频。
pub const DEFAULT_IDLE_FPS: u32 = 30;
impl WindowDesc {
    /// 创建窗口描述。裸宽高按 **vireo 逻辑像素** 处理（vireo 用户坐标系）——
    /// `Some(dpi_override)` 下物理 = 逻辑 × dpi，`None` 下物理 = 逻辑 × OS 系统 DPI。
    /// 需要物理像素时用 [`WindowDesc::size`] builder 显式声明 `Px` 意图。
    pub fn new(title: &str, width: u32, height: u32) -> Self {
        Self {
            title: title.to_string(),
            size: (Pp::Dp(dp(width as f64)), Pp::Dp(dp(height as f64))),
            dpi_override: None,
            min_size: None,
            max_size: None,
            position: None,
            parent_window: None,
            resizable: true,
            fullscreen: None,
            maximized: false,
            visible: true,
            preparable: true,
            transparent: false,
            frame_style: FrameStyle::Normal,
            window_level: WindowLevel::default(),
            window_icon: None,
            theme: None,
            resize_increments: None,
            content_protected: false,
            active: true,
            cursor: Cursor::default(),
            enabled_buttons: winit::window::WindowButtons::all(),
            blur: false,
            present_mode: wgpu::PresentMode::AutoVsync,
            anti_aliasing: AntiAliasing::None,
            max_fps: Some(DEFAULT_MAX_FPS),
            idle_cap: Some(DEFAULT_IDLE_FPS),
            drag_cap: true,
            frame_latency: 2,
        }
    }

    /// 自定义 vireo 层 dpi 覆盖（vireo 逻辑像素 → 物理像素换算因子）。
    ///
    /// - `None`（默认）：vireo 逻辑即 winit 逻辑，OS 系统 DPI 正常参与
    ///   （物理 = 逻辑 × OS 缩放）。
    /// - `Some(v)`：**vireo 全自持像素**——vireo 逻辑为源真相，物理 = 逻辑 × v，
    ///   窗口对 OS 的系统 DPI 缩放被忽略（150% 显示器上物理窗口会显得比其它应用小，
    ///   普通 UI 应用需斟酌；适合「以固定像素设计」的游戏/谱面编辑器）。
    /// - `Some(1.0)`：逻辑 = 物理（旧 `high_dpi(true)` 行为）。
    ///
    /// 这是 vireo 层的坐标约定，**不**设置 winit 的 `scale_factor_override`——窗口的
    /// `dpi_override` 只参与 vireo 内部 scale / logical 换算、鼠标坐标换算与
    /// `metrics().scale_factor`，以及本 desc 尺寸族字段的物理化。运行时可用
    /// [`crate::window::VireoWindow::set_dpi_override`] 切换（保持 vireo 逻辑尺寸、resize 物理窗口）。
    pub fn dpi_override(mut self, dpi: Option<f64>) -> Self {
        debug_assert!(
            dpi.is_none_or(|d| d.is_finite() && d > 0.0),
            "dpi_override must be None or finite >0"
        );
        self.dpi_override = dpi;
        self
    }

    /// 显式设置初始客户区尺寸，覆盖 [`WindowDesc::new`] 的默认值。尺寸族
    /// （`size`/`min_size`/`max_size`/`resize_increments`）与 `position` 的数值
    /// 均由调用点类型声明意图（[`Pp::Px`] = 物理像素，[`Pp::Dp`] = vireo 逻辑像素；
    /// 裸数值默认 = [`Pp::Dp`]），不再随 `dpi_override` 翻转语义。
    pub fn size<W: Into<Pp>, H: Into<Pp>>(mut self, width: W, height: H) -> Self {
        self.size = (width.into(), height.into());
        self
    }

    pub fn min_size<W: Into<Pp>, H: Into<Pp>>(mut self, width: W, height: H) -> Self {
        self.min_size = Some((width.into(), height.into()));
        self
    }

    pub fn max_size<W: Into<Pp>, H: Into<Pp>>(mut self, width: W, height: H) -> Self {
        self.max_size = Some((width.into(), height.into()));
        self
    }

    pub fn position<W: Into<Pp>, H: Into<Pp>>(mut self, x: W, y: H) -> Self {
        self.position = Some((x.into(), y.into()));
        self
    }

    /// 设置父窗口句柄（rwh_06 `RawWindowHandle`），本窗口成为其子窗口。
    /// `None`（默认）= 顶层窗口。
    ///
    /// ## Safety
    /// 传入的句柄必须有效且在本窗口存活期间保持存在（rwh_06 winit 契约）。
    ///
    /// ## Platform-specific
    /// - **Windows**：子窗口带 `WS_CHILD`，被限制在父窗口客户区内。
    /// - **X11**：子窗口被限制在父窗口客户区内。
    /// - **Android / iOS / Wayland / Web**：不支持。
    pub unsafe fn parent_window(
        mut self,
        handle: winit::raw_window_handle::RawWindowHandle,
    ) -> Self {
        self.parent_window = Some(SendRawWindowHandle(handle));
        self
    }

    /// 建窗期是否允许用户调整窗口大小。默认 `true`。
    ///
    /// ## Platform-specific
    ///
    /// - **Android：无效果。** winit Android 后端不实现 `with_resizable`，
    ///   本 builder 只是把值记下来然后丢弃，不报错也不告警。移动端的窗口尺寸
    ///   由 Activity 主题与系统决定，vireo 无法表达「禁止调整大小」。
    pub fn resizable(mut self, resizable: bool) -> Self {
        self.resizable = resizable;
        self
    }

    /// 建窗期是否全屏。
    ///
    /// ## Platform-specific
    ///
    /// - **Android：无效果。** winit Android 后端不实现 `with_fullscreen`；
    ///   且 Android Activity 本来就是全屏的。沉浸式（隐藏系统栏）请用
    ///   [`crate::platform::android::WindowExtAndroid::set_system_bars`]。
    pub fn fullscreen(mut self, fullscreen: Fullscreen) -> Self {
        self.fullscreen = Some(fullscreen);
        self
    }

    /// 建窗期是否最大化。
    ///
    /// ## Platform-specific
    ///
    /// - **Android：无效果。** winit Android 后端忽略 `with_maximized`。
    /// - 多数 Linux WM / macOS 的最大化由窗口管理器决定，可能被用户主题忽略；
    ///   验证方式：运行后读 [`crate::VireoWindow::is_maximized`]。
    pub fn maximized(mut self, maximized: bool) -> Self {
        self.maximized = maximized;
        self
    }

    /// 建窗期是否可见。默认 `true`。
    ///
    /// ## Platform-specific
    ///
    /// - **Android：半生效**，见字段文档 [`Self::visible`]（winit 忽略
    ///   `with_visible`，vireo 改走 `preparable` 路径）。
    pub fn visible(mut self, visible: bool) -> Self {
        self.visible = visible;
        self
    }

    /// 创建时先隐藏、首帧渲染完成后再显示（`visible=true` 时生效）。默认 `true`。
    /// 见字段文档；设 `false` 回到创建即显示的旧行为。
    pub fn preparable(mut self, preparable: bool) -> Self {
        self.preparable = preparable;
        self
    }

    /// 窗口透明，见同名字段文档（合成 alpha 模式、预乘清屏色与平台差异）。
    pub fn transparent(mut self, transparent: bool) -> Self {
        self.transparent = transparent;
        self
    }

    /// 窗口边框样式（标题栏 + resize 边框的组合语义）。默认
    /// [`FrameStyle::Normal`]。见 [`FrameStyle`] 各变体文档。
    pub fn frame_style(mut self, frame_style: FrameStyle) -> Self {
        self.frame_style = frame_style;
        self
    }

    pub fn window_level(mut self, level: WindowLevel) -> Self {
        self.window_level = level;
        self
    }

    /// 设置窗口图标（最高优先级；不设则用库内置 vireo logo，与启动目录无关）。
    /// 任务栏图标另见 `vireo::platform::windows::WindowExtWindows::set_taskbar_icon`。
    /// 建窗期窗口图标。
    ///
    /// ## Platform-specific
    ///
    /// - **Android：无效果。** winit Android 后端忽略 `with_window_icon`；
    ///   应用图标是**打包期** manifest 的 `android:icon`（res/mipmap 资源），
    ///   启动器 / 任务栏 / 最近任务用的是那一张。运行时改不了。
    pub fn icon(mut self, icon: Icon) -> Self {
        self.window_icon = Some(icon);
        self
    }

    /// 从图片加载窗口图标（PNG/JPG/BMP），来源由
    /// [`Source`](crate::asset::Source) 指定。
    ///
    /// ```ignore
    /// WindowDesc::new(..).icon_from(Source::asset("logo.png"))    // 随包资源（安卓可用）
    /// WindowDesc::new(..).icon_from(Source::path("assets/a.png")) // 文件系统
    /// ```
    ///
    /// 这是**最佳努力**版本：任一步失败（读/解码/`Icon` 构造）打 `log::warn!` 并保持
    /// 原图标不变。需要程序化处理失败用 [`Self::try_icon_from`]（返回 `Result`）——
    /// 两者共用同一份解码逻辑，只是错误去向不同。
    ///
    /// ## Platform-specific
    ///
    /// - **Android：无效果**（同 [`Self::icon`]）—— 但**读取仍会执行**，所以错名依然
    ///   会打 `log::warn!`，别把它当成 Android 上的可用 API。
    pub fn icon_from(self, src: crate::asset::Source<'_>) -> Self {
        match Self::decode_icon(src) {
            Ok(icon) => self.icon(icon),
            Err(e) => {
                log::warn!("vireo WindowDesc::icon_from({src:?}) failed: {e} — icon unchanged");
                self
            }
        }
    }

    /// 从图片加载窗口图标，失败返回 [`VireoError`]（不打印、不改图标）。
    ///
    /// 语义与 [`Self::icon_from`] 相同，区别只在错误去向。
    pub fn try_icon_from(
        mut self,
        src: crate::asset::Source<'_>,
    ) -> Result<Self, crate::error::VireoError> {
        let icon = Self::decode_icon(src)?;
        self.window_icon = Some(icon);
        Ok(self)
    }

    fn decode_icon(src: crate::asset::Source<'_>) -> Result<Icon, crate::error::VireoError> {
        let data = src.read()?;
        let img = image::load_from_memory(&data)
            .map_err(|e| crate::error::VireoError::Other(format!("decode icon: {e}")))?;
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        Icon::from_rgba(rgba.into_raw(), w, h)
            .map_err(|e| crate::error::VireoError::Other(format!("Icon::from_rgba: {e:?}")))
    }

    pub fn theme(mut self, theme: winit::window::Theme) -> Self {
        self.theme = Some(theme);
        self
    }

    pub fn resize_increments<W: Into<Pp>, H: Into<Pp>>(mut self, width: W, height: H) -> Self {
        self.resize_increments = Some((width.into(), height.into()));
        self
    }

    pub fn content_protected(mut self, protected: bool) -> Self {
        self.content_protected = protected;
        self
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    pub fn cursor(mut self, cursor: Cursor) -> Self {
        self.cursor = cursor;
        self
    }

    pub fn enabled_buttons(mut self, buttons: winit::window::WindowButtons) -> Self {
        self.enabled_buttons = buttons;
        self
    }

    pub fn blur(mut self, blur: bool) -> Self {
        self.blur = blur;
        self
    }

    /// 本窗口帧率上限（`None` = 不限制）。默认 [`DEFAULT_MAX_FPS`]。
    pub fn max_fps(mut self, fps: impl Into<Option<u32>>) -> Self {
        self.max_fps = fps.into();
        self
    }

    /// 空闲自动降频上限（默认 [`DEFAULT_IDLE_FPS`]；`None` = 关闭）。
    pub fn idle_cap(mut self, fps: impl Into<Option<u32>>) -> Self {
        self.idle_cap = fps.into();
        self
    }

    /// 拖动 resize 期间是否压到显示器刷新率（默认 `true`；见 [`Self::drag_cap`]）。
    pub fn drag_cap(mut self, enabled: bool) -> Self {
        self.drag_cap = enabled;
        self
    }

    pub fn present_mode(mut self, mode: wgpu::PresentMode) -> Self {
        self.present_mode = mode;
        self
    }

    /// 期望最大在途帧（`desired_maximum_frame_latency`）。DX12 下 buffer 数 =
    /// latency + 1；默认 2（3 buffer）。设为 1 则只有 2 buffer（vsync 拖动时
    /// camera 时差更小，但无 vsync 峰值下降）。详见 [`WindowDesc::frame_latency`]。
    pub fn frame_latency(mut self, latency: u32) -> Self {
        self.frame_latency = latency;
        self
    }

    pub fn anti_aliasing(mut self, aa: AntiAliasing) -> Self {
        self.anti_aliasing = aa;
        self
    }
}

#[cfg(test)]
mod cap_tests {
    use super::{DEFAULT_MAX_FPS, WindowDesc};

    /// 默认：有上限（240）且拖动期压刷新率。
    #[test]
    fn desc_defaults_are_capped() {
        let d = WindowDesc::new("t", 800, 600);
        assert_eq!(d.max_fps, Some(DEFAULT_MAX_FPS));
        assert_eq!(DEFAULT_MAX_FPS, 240);
        assert!(d.drag_cap, "拖动期默认压到刷新率");
    }

    /// 空闲降频默认 30，且可关。
    #[test]
    fn idle_cap_defaults_and_override() {
        let d = WindowDesc::new("t", 400, 300);
        assert_eq!(d.idle_cap, Some(super::DEFAULT_IDLE_FPS));
        assert_eq!(super::DEFAULT_IDLE_FPS, 30);
        assert_eq!(WindowDesc::new("t", 400, 300).idle_cap(None).idle_cap, None);
        assert_eq!(
            WindowDesc::new("t", 400, 300).idle_cap(Some(10)).idle_cap,
            Some(10)
        );
    }

    /// builder 可显式关掉上限 / 拖动 cap。
    #[test]
    fn desc_builders_override_defaults() {
        let d = WindowDesc::new("t", 800, 600).max_fps(None).drag_cap(false);
        assert_eq!(d.max_fps, None);
        assert!(!d.drag_cap);

        let d2 = WindowDesc::new("t", 800, 600).max_fps(Some(60));
        assert_eq!(d2.max_fps, Some(60));
    }
}
