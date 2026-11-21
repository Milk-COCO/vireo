use rustc_hash::FxHashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};

use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy},
    window::{Icon, WindowAttributes, WindowId},
};

use crate::App;
use crate::app::{CreateWindowRequest, RunChannels, panic_payload_to_string, supervisor_loop};
use crate::dpi::{dim_to_winit_position, dim_to_winit_size, to_pixel_size};
use crate::gpu::GpuContext;
use crate::platform::windows::win_hwnd;
use crate::render::Renderer;
use crate::window::{CloseSource, FrameStyle, WindowDesc, WinitEvent};

/// 透明窗口该用的 surface 合成 alpha 模式。
///
/// vireo 的形状/文字统一用 `SrcAlpha / OneMinusSrcAlpha` 混合，清屏色按预乘值给出，
/// 所以 framebuffer 里存的是**预乘 alpha** —— 对应 [`wgpu::CompositeAlphaMode::PreMultiplied`]。
/// 只有在后端不提供预乘模式时才退到 `PostMultiplied`（合成器会再乘一次 alpha，
/// 半透明区域会偏暗；这是近似，不是等价）。
///
/// 不透明的窗口一律 `Auto`：alpha 通道不参与合成，选什么都不该改变行为。
fn composite_alpha_mode(
    transparent: bool,
    supported: &[wgpu::CompositeAlphaMode],
) -> wgpu::CompositeAlphaMode {
    use wgpu::CompositeAlphaMode as A;
    if !transparent {
        return A::Auto;
    }
    if supported.contains(&A::PreMultiplied) {
        A::PreMultiplied
    } else if supported.contains(&A::PostMultiplied) {
        A::PostMultiplied
    } else if supported.contains(&A::Inherit) {
        A::Inherit
    } else {
        A::Auto
    }
}

/// `window_callbacks` 槽位上限 —— 只防「无效 WindowIndex 撑爆内存」这一种情况。
///
/// handle 来自 `App::next_handle` 单调分配，正常运行期窗口数远小于此。
/// 回调注册走 `cb_tx`、建窗走 `create_tx`，**两个独立 channel 无顺序保证**，
/// 所以回调可能先于建窗到达；到达时槽还不存在，我们**按 handle 提前建槽**
/// （见 `about_to_wait` 里 drain `cb_rx` 的处理），这才是符合语义的修复 —— 回调
/// 本来就只依赖 handle，不依赖窗口对象是否已创建。
pub(crate) const MAX_CALLBACK_SLOTS: usize = 4096;

/// 确保 `window_callbacks` 存在 `handle` 槽；返回 `false` 表示 handle 越界、
/// 该注册应被丢弃。
///
/// 抽出独立函数是为了能脱离 EventLoop 做单测 —— drain 本身要 winit 事件循环，
/// `cargo test --lib` 里跑不起来。
pub(crate) fn ensure_callback_slot(
    slots: &mut Vec<crate::input::InputCallbacks>,
    handle: usize,
) -> bool {
    if slots.len() > handle {
        return true; // 槽已存在
    }
    if handle >= MAX_CALLBACK_SLOTS {
        return false; // 无效 WindowIndex，不扩容（否则一次误传就能吃掉 GB 内存）
    }
    slots.resize_with(handle + 1, crate::input::InputCallbacks::default);
    true
}

/// 问一遍这个窗口注册的**关窗许可**钩子：全部返回 `CloseAction::Allow` 才允许关闭。
///
/// - 空表（绝大多数窗口）直接放行，一次 Vec `is_empty` 判定，无分配；
/// - 按注册顺序跑，**遇 `Cancel` 立即返回**（短路：后面的钩子不再执行）；
/// - 单条 panic → 按「放行」处理（fail-open）+ `log::error!`。
///   fail-closed 会让一个 bug 变成「窗口永远关不掉、只能 taskkill」，
///   那是比「少拦一次」更坏的结果。
///
/// 抽成 free function 是为了能脱离 winit 事件循环做单测（`Runner` 没法在
/// `cargo test --lib` 里构造）。
pub(crate) fn close_veto_allows(
    cbs: &mut crate::input::InputCallbacks,
    source: crate::window::CloseSource,
) -> bool {
    for cb in &mut cbs.on_close_requested {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(source))) {
            Ok(crate::window::CloseAction::Allow) => {}
            Ok(crate::window::CloseAction::Cancel) => return false,
            Err(payload) => log::error!(
                "vireo: on_close_requested callback panicked (treated as ALLOW): {}",
                crate::app::supervisor::panic_payload_to_string(payload)
            ),
        }
    }
    true
}

/// 依次执行 [`App::on_exit`](crate::app::App::on_exit) 注册的收尾钩子（`FnOnce`，只跑一次）。
///
/// 单条 panic 被捕获 + `log::error!`：**绝不允许**一个用户 bug 把退出流程卡住
/// （那会复现仓库最痛的历史 bug —— 窗口没了、进程不退、exe 被锁）。
///
/// 抽成 free function 是为了能单测（`Runner` 无法在 `cargo test --lib` 里构造）。
pub(crate) fn fire_exit_hooks(
    hooks: Vec<Box<dyn FnOnce(crate::app::ExitReason) + Send>>,
    reason: crate::app::ExitReason,
) {
    for hook in hooks {
        if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(reason)))
        {
            log::error!(
                "vireo: on_exit callback panicked: {}",
                crate::app::supervisor::panic_payload_to_string(payload)
            );
        }
    }
}

/// 把一轮注册（`src`）里的回调并入该窗口的槽（`dst`）。
///
/// 用**穷举解构**而不是逐字段 `append`：`InputCallbacks` 加字段而这里忘了处理时，
/// 编译直接失败。这个类目已经踩过两次（建窗前注册被静默丢弃 → `ensure_callback_slot`；
/// 加 `on_closing` 时没进 drain 列表 → 注册静默消失），所以用编译器兜底，
/// 不再靠"记得同步这里"的注释。
///
/// `on_thumb_button` 不在这里处理：它要绑到 hwnd 上（`set_thumbar_callback`），
/// 由调用方在拿到 hwnd 后单独 take。
pub(crate) fn absorb_callbacks(
    dst: &mut crate::input::InputCallbacks,
    src: &mut crate::input::InputCallbacks,
) {
    let crate::input::InputCallbacks {
        on_key_down,
        on_key_up,
        on_mouse_down,
        on_mouse_up,
        on_scroll,
        on_cursor_entered,
        on_cursor_left,
        on_touch,
        on_focus_gained,
        on_focus_lost,
        on_modifiers_changed,
        on_ime,
        on_file_dropped,
        on_file_hovered,
        on_file_hover_cancelled,
        on_moved,
        on_theme_changed,
        on_resized,
        on_close_requested,
        on_closing,
        on_thumb_button: _, // 调用方处理（需要 hwnd）
    } = src;
    dst.on_key_down.append(on_key_down);
    dst.on_key_up.append(on_key_up);
    dst.on_mouse_down.append(on_mouse_down);
    dst.on_mouse_up.append(on_mouse_up);
    dst.on_scroll.append(on_scroll);
    dst.on_cursor_entered.append(on_cursor_entered);
    dst.on_cursor_left.append(on_cursor_left);
    dst.on_touch.append(on_touch);
    dst.on_focus_gained.append(on_focus_gained);
    dst.on_focus_lost.append(on_focus_lost);
    dst.on_modifiers_changed.append(on_modifiers_changed);
    dst.on_ime.append(on_ime);
    dst.on_file_dropped.append(on_file_dropped);
    dst.on_file_hovered.append(on_file_hovered);
    dst.on_file_hover_cancelled.append(on_file_hover_cancelled);
    dst.on_moved.append(on_moved);
    dst.on_theme_changed.append(on_theme_changed);
    dst.on_resized.append(on_resized);
    dst.on_close_requested.append(on_close_requested);
    dst.on_closing.append(on_closing);
}

/// winit 事件循环宿主（Runner）：运行在 OS 主线程上，负责创建窗口和转发事件。
pub struct Runner {
    event_tx: mpsc::Sender<WinitEvent>,
    cb_rx: mpsc::Receiver<(usize, crate::input::InputCallbacks)>,
    exit_rx: mpsc::Receiver<crate::app::ExitReason>,
    exit_ack_tx: mpsc::Sender<()>,
    /// 自唤醒代理（`about_to_wait` 调 `exit()` 后再发一次 wake；见该处注释）。
    wake_proxy: Option<EventLoopProxy<()>>,
    frame_style_rx: mpsc::Receiver<(isize, FrameStyle)>,
    aspect_ratio_rx: mpsc::Receiver<(isize, Option<f64>)>,
    nc_rx: mpsc::Receiver<(isize, crate::platform::windows::NcUpdate)>,
    create_rx: mpsc::Receiver<CreateWindowRequest>,
    close_rx: mpsc::Receiver<usize>,
    hwnds: Vec<isize>,
    id_to_handle: FxHashMap<WindowId, usize>,
    /// 每窗口的换算因子：`(实时 scale_factor, dpi_override)`。
    ///
    /// 存在的唯一理由：`InputCallbacks::on_touch` 在 **winit 线程**上派发，
    /// 那里拿不到 `VireoWindow`（它住渲染线程），而 winit 的 `Touch::location`
    /// 是**物理像素**。不除以有效因子，callback 路径在所有 scale≠1 的平台
    /// （Windows 150% / Retina / Android 2.8x）都会给错坐标。
    ///
    /// 有效值 = `dpi_override.unwrap_or(scale_factor)`，与
    /// `Renderer::new` 收到的 `scale`、`window/mod.rs` 轮询路径用的
    /// `applied_dpi_override.unwrap_or(scale_factor)` 三者保持一致。
    ///
    /// `InputState::touches` 轮询路径由渲染线程自己算，不依赖这份缓存。
    window_scale: FxHashMap<usize, (f64, Option<f64>)>,
    window_callbacks: Vec<crate::input::InputCallbacks>,
    default_icon: Option<Icon>,
    instance: wgpu::Instance,
    gpu: Arc<GpuContext>,
    /// App 的共享句柄。**唯一用途**：退出时 `mem::take` 出 `App::on_exit` 的钩子表
    /// （`AppInner::exit_hooks`）—— 钩子必须在 winit 线程跑（与所有 `on_*` 一致），
    /// 而这台线程原本拿不到 `App`。
    app: App,
    created: bool,
    resumed_fired: bool,
}

impl Runner {
    fn handle_for(&self, window_id: WindowId) -> Option<usize> {
        self.id_to_handle.get(&window_id).copied()
    }

    /// 该窗口「物理像素 → 逻辑像素」的除数。未知窗口回退 `1.0`（等价于不换算，
    /// 与 `scale=1.0` 的桌面行为一致，不会凭空引入偏移）。
    fn effective_scale(&self, handle: usize) -> f64 {
        self.window_scale
            .get(&handle)
            .and_then(|(sf, ov)| ov.or(Some(*sf)))
            .unwrap_or(1.0)
    }

    fn send(&self, event: WinitEvent) {
        let _ = self.event_tx.send(event);
    }

    /// 完整关窗路径：**关窗许可** / on_closing / NC 状态清理 / 发 `WinitEvent::CloseRequested`。
    ///
    /// 这是唯一的关窗咽喉：`WindowEvent::CloseRequested`（点 X / Alt+F4 / 自绘标题栏按钮，
    /// 来源记作 `CloseSource::User`）与 `VireoWindow::close()`（经 `close_rx`，
    /// 来源记作 `CloseSource::Programmatic`）都汇到这里。否决在**第一行**判定 ——
    /// 一旦被拒，`on_closing` 不会被消耗、NC 状态不动、事件不发，窗口完全无感。
    ///
    /// 注意 `SupervisorAction::CloseAll`（main 返回后的批量收尾与设备丢失）**不经过**
    /// 这里，它直接在 supervisor 侧应用 `CloseRequested` —— 那里不能问许可（main 已死、
    /// 没人能驱动 UI，问也只会把进程锁死），也跑不了 `on_closing`（用户回调只允许在
    /// winit / 渲染线程上跑）。统一收尾走 `App::on_exit`。
    fn request_close(&mut self, handle: usize, source: CloseSource) {
        if let Some(cbs) = self.window_callbacks.get_mut(handle)
            && !close_veto_allows(cbs, source)
        {
            crate::app::exit_log(&format!(
                "request_close: vetoed by on_close_requested (handle={handle}, source={source:?})"
            ));
            return;
        }
        if let Some(cbs) = self.window_callbacks.get_mut(handle) {
            for hook in cbs.on_closing.drain(..) {
                hook();
            }
        }
        if let Some(&hwnd) = self.hwnds.get(handle)
            && hwnd != 0
        {
            crate::platform::windows::nc_remove(hwnd);
            crate::platform::windows::drop_thumbar_icons(hwnd);
            crate::platform::windows::drop_overlay_icons(hwnd);
            crate::platform::windows::clear_thumbar_callback(hwnd);
            crate::platform::windows::remove_window_icons_entry(hwnd);
        }
        self.send(WinitEvent::CloseRequested { handle });
    }

    fn create_attrs(
        desc: &WindowDesc,
        default_icon: &Option<Icon>,
        os_scale: f64,
    ) -> WindowAttributes {
        let mut attrs = WindowAttributes::default()
            .with_title(&desc.title)
            .with_inner_size(dim_to_winit_size(
                desc.size.0,
                desc.size.1,
                desc.dpi_override,
                os_scale,
            ))
            .with_resizable(desc.resizable)
            .with_maximized(desc.maximized)
            .with_visible(desc.visible && !desc.preparable)
            .with_transparent(desc.transparent)
            .with_decorations(desc.frame_style.decorated())
            .with_window_level(desc.window_level)
            .with_content_protected(desc.content_protected)
            .with_active(desc.active)
            .with_blur(desc.blur)
            .with_cursor(desc.cursor.clone())
            .with_enabled_buttons(desc.enabled_buttons);
        if let Some(d) = desc.min_size {
            attrs =
                attrs.with_min_inner_size(dim_to_winit_size(d.0, d.1, desc.dpi_override, os_scale));
        }
        if let Some(d) = desc.max_size {
            attrs =
                attrs.with_max_inner_size(dim_to_winit_size(d.0, d.1, desc.dpi_override, os_scale));
        }
        if let Some(d) = desc.position {
            attrs =
                attrs.with_position(dim_to_winit_position(d.0, d.1, desc.dpi_override, os_scale));
        }
        if let Some(ref fs) = desc.fullscreen {
            attrs = attrs.with_fullscreen(Some(fs.clone()));
        }
        let icon = desc.window_icon.as_ref().or(default_icon.as_ref());
        if let Some(icon) = icon {
            attrs = attrs.with_window_icon(Some(icon.clone()));
        }
        if let Some(theme) = desc.theme {
            attrs = attrs.with_theme(Some(theme));
        }
        if let Some(d) = desc.resize_increments {
            attrs = attrs.with_resize_increments(dim_to_winit_size(
                d.0,
                d.1,
                desc.dpi_override,
                os_scale,
            ));
        }
        if let Some(ph) = desc.parent_window {
            attrs = unsafe { attrs.with_parent_window(Some(ph.0)) };
        }
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::WindowAttributesExtMacOS;
            if desc.frame_style == FrameStyle::HiddenTitlebar {
                attrs = attrs
                    .with_title_hidden(true)
                    .with_titlebar_transparent(true)
                    .with_fullsize_content_view(true);
            }
        }
        attrs
    }

    fn create_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        handle: usize,
        desc: &WindowDesc,
        init_duration: f64,
    ) {
        if self.window_callbacks.len() <= handle {
            self.window_callbacks
                .resize_with(handle + 1, crate::input::InputCallbacks::default);
        }
        let os_scale = event_loop
            .primary_monitor()
            .map(|m| m.scale_factor())
            .unwrap_or(1.0);
        let attrs = Self::create_attrs(desc, &self.default_icon, os_scale);
        let window = Arc::new(event_loop.create_window(attrs).unwrap());
        if let Some(hwnd) = win_hwnd(&window) {
            let fs = desc.frame_style;
            if !fs.has_titlebar() && fs.has_border() {
                crate::platform::windows::install(hwnd, false, true);
            }
            if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                for cb in std::mem::take(&mut cbs.on_thumb_button) {
                    crate::platform::windows::set_thumbar_callback(hwnd, cb);
                }
            }
            if self.hwnds.len() <= handle {
                self.hwnds.resize(handle + 1, 0);
            }
            self.hwnds[handle] = hwnd;
        }
        let surface = self.instance.create_surface(window.clone()).unwrap();
        let window_id = window.id();

        let scale = desc.dpi_override.unwrap_or(window.scale_factor()) as f32;
        let dpi = window.scale_factor() as f32;
        self.window_scale
            .insert(handle, (window.scale_factor(), desc.dpi_override));
        let s = to_pixel_size(
            window.inner_size().width as f64,
            window.inner_size().height as f64,
            desc.dpi_override.unwrap_or(dpi as f64),
        );
        let (logical_w, logical_h) = (s.width.dp.0 as f32, s.height.dp.0 as f32);
        let renderer = Renderer::new(
            self.gpu.clone(),
            logical_w,
            logical_h,
            window.inner_size().width,
            window.inner_size().height,
            scale,
            dpi,
        );

        let caps = surface.get_capabilities(&self.gpu.adapter);
        let alpha_mode = composite_alpha_mode(desc.transparent, &caps.alpha_modes);
        if desc.transparent
            && !matches!(
                alpha_mode,
                wgpu::CompositeAlphaMode::PreMultiplied | wgpu::CompositeAlphaMode::PostMultiplied
            )
        {
            // 没有预乘/后乘合成模式：透明可能整块失效（退回不透明）。静默失败最难查。
            let hint = if self.gpu.adapter.get_info().backend == wgpu::Backend::Dx12 {
                " DX12 can use a DirectComposition swapchain instead: set \
                 WGPU_DX12_PRESENTATION_SYSTEM=visual (or Dx12SwapchainKind::DxgiFromVisual), \
                 which does support premultiplied alpha."
            } else {
                ""
            };
            ::log::warn!(
                "transparent window requested, but the {:?} surface only offers {:?}; \
                 using {:?}, so compositing may stay opaque.{hint}",
                self.gpu.adapter.get_info().backend,
                caps.alpha_modes,
                alpha_mode
            );
        }
        let fmt = if caps.formats.contains(&self.gpu.surface_format()) {
            self.gpu.surface_format()
        } else {
            caps.formats[0]
        };
        if self.gpu.surface_format() != fmt {
            self.gpu.set_surface_format(fmt);
            self.gpu.clear_pipelines();
            self.gpu
                .text_ctx()
                .ensure_text_format(&self.gpu.device, fmt);
        }
        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: fmt,
            width: window.inner_size().width.max(1),
            height: window.inner_size().height.max(1),
            present_mode: desc.present_mode,
            alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: desc.frame_latency,
            color_space: wgpu::SurfaceColorSpace::Auto,
        };

        self.id_to_handle.insert(window_id, handle);
        self.send(WinitEvent::WindowCreated {
            handle,
            window,
            surface,
            surface_config,
            renderer,
            dpi_scale: dpi,
            dpi_override: desc.dpi_override,
            aa: desc.anti_aliasing,
            init_duration,
            frame_style: desc.frame_style,
            pending_show: desc.visible && desc.preparable,
            max_fps: desc.max_fps,
            drag_cap: desc.drag_cap,
            idle_cap: desc.idle_cap,
        });
    }
}

impl ApplicationHandler for Runner {
    /// 跨平台内存压力通知（Android `onTrimMemory` / iOS memory warning）。
    ///
    /// **零 JNI**：winit 是唯一把 Android 生命周期事件**正常转发**出来的那个
    /// —— `MainEvent::LowMemory => Event::MemoryWarning`
    /// （`winit-0.30.13/src/platform_impl/android/mod.rs:265-267`），其余
    /// `Stop` / `Destroy` / `SaveState` 都是 `warn!("TODO")`。
    ///
    /// 这里只推进代号，真正的回调由渲染线程在观察到代号变化后 fire
    /// （见 `AppInner::fire_memory_warnings`）。
    fn memory_warning(&mut self, _event_loop: &ActiveEventLoop) {
        self.send(WinitEvent::MemoryWarning);
    }

    /// surface 已知死亡（移动端：native window 被拆掉，`Resumed` 之前保证为空）。
    ///
    /// 只置脏旗，不碰 surface 本体 —— surface 所有权在渲染线程。
    /// 渲染线程在 `draw_frame` 帧首看到旗即跳过一切 surface 调用（`configure`
    /// 打在死对象上会直接走 wgpu fatal handler panic，真机实测过）；
    /// `Resumed` 清旗后首帧重建。桌面 winit 永不发此事件，零行为变化。
    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        crate::platform::android_lifecycle::mark_surface_stale();
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        // 与 suspended() 配对：native window 重新有效，允许渲染线程重建 surface。
        // 首次启动时清一个从未置位的旗，无事发生；`created` 守卫不受影响。
        crate::platform::android_lifecycle::clear_surface_stale();
        if self.created {
            return;
        }
        self.created = true;
        self.resumed_fired = true;
        while let Ok(req) = self.create_rx.try_recv() {
            self.create_window(
                event_loop,
                req.handle as usize,
                &req.desc,
                req.init_duration,
            );
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Destroy 后 loop 若 parked-deaf，等 supervisor 的 exit 握手等于永远等
        // （真机实测：ack 5s 兜底也救不了，parked 的循环不再迭代，supervisor 的
        // exit(0) 又会被 ART 拦成 SIGABRT —— 两条路都走过，全灭）。
        // Destroy 送达的这次迭代一定会跑到这里 —— 直接 ack + exit + 返回，
        // 不再依赖后续迭代。supervisor 侧照常收尾（ack 瞬间到，不用等 5s）。
        // 非安卓 `is_destroyed` 恒 false，零行为变化。
        if crate::platform::android_lifecycle::is_destroyed() {
            let _ = self.exit_ack_tx.send(());
            event_loop.exit();
            return;
        }
        let mut exit_reason: Option<crate::app::ExitReason> = None;
        let mut exit_hits = 0u32;
        while let Ok(reason) = self.exit_rx.try_recv() {
            exit_reason = Some(reason);
            exit_hits += 1;
        }
        if self.resumed_fired {
            let mut n = 0u32;
            while let Ok(req) = self.create_rx.try_recv() {
                n += 1;
                self.create_window(
                    event_loop,
                    req.handle as usize,
                    &req.desc,
                    req.init_duration,
                );
            }
            if n > 0 {
                crate::app::exit_log(&format!("about_to_wait: drained {} create", n));
            }
        }
        while let Ok((handle, mut reg)) = self.cb_rx.try_recv() {
            // 回调注册**不要求窗口已存在** —— 它只是往「handle 槽」里追加闭包，
            // 和窗口对象何时被创建无关。所以槽缺失时要**在这里建**，不能当成错误。
            //
            // 为什么必须建（实测必现的竞态，不是理论问题）：
            //   `App::window()` 走 `create_tx`，而 `App::on_*()` 走 `cb_tx`
            //   —— **两个独立 channel，跨 channel 没有顺序保证**。于是一轮
            //   `about_to_wait` 里完全可能：先 drain `create_rx` 时创建请求还没进
            //   （此刻 len=0），紧接着 drain `cb_rx` 却已收到回调 → 旧代码
            //   `get_mut(handle)` 返回 `None` → **整个注册被静默丢弃，零日志**。
            //   Android 的跨线程入口（用户 main 在 8347、winit 在 8335）下
            //   `app.on_touch(idx, ..)` 写在 `app.run(..)` 之前必丢，已实测确认。
            //
            // 提前建槽是安全的：`window_callbacks` 只增不减（窗口关闭也不截断，
            // 见本文件 `create_window` 是唯一的扩容点）。
            if !ensure_callback_slot(&mut self.window_callbacks, handle) {
                // 防无效 WindowIndex 撑爆内存（handle 是 App 单调分配的
                // `next_handle`，正常远小于此上限）。
                ::log::warn!(
                    "vireo: dropping on_* registration for handle {handle}: \
                     exceeds MAX_CALLBACK_SLOTS ({MAX_CALLBACK_SLOTS}); \
                     this WindowIndex is very likely stale (window never created, or already closed)"
                );
                continue;
            }
            if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                absorb_callbacks(cbs, &mut reg);
                if handle < self.hwnds.len() && self.hwnds[handle] != 0 {
                    for cb in std::mem::take(&mut reg.on_thumb_button) {
                        crate::platform::windows::set_thumbar_callback(self.hwnds[handle], cb);
                    }
                }
            }
        }
        while let Ok((hwnd, style)) = self.frame_style_rx.try_recv() {
            if !style.has_titlebar() && style.has_border() {
                crate::platform::windows::set_frame(hwnd, false, true);
            } else {
                crate::platform::windows::remove(hwnd);
            }
        }
        while let Ok((hwnd, ratio)) = self.aspect_ratio_rx.try_recv() {
            crate::platform::windows::set_aspect_ratio(hwnd, ratio);
        }
        while let Ok((hwnd, upd)) = self.nc_rx.try_recv() {
            crate::platform::windows::nc_apply(hwnd, upd);
        }
        while let Ok(handle) = self.close_rx.try_recv() {
            crate::app::exit_log(&format!("about_to_wait: close handle={}", handle));
            self.request_close(handle, crate::window::CloseSource::Programmatic);
        }
        // 安卓主题变化（渲染线程 poll 到 config 变化，见 poll_android_theme）：
        // 复用 ThemeChanged 的回调循环派发。桌面走 WindowEvent 那条，这里只在
        // 安卓有东西可取（其它平台 take 恒 None，零开销）。
        // 水平触发：只保证最终值送达，快速连切的中间值可能合并。
        if let Some(dark) = crate::platform::android_lifecycle::take_android_theme() {
            let theme = if dark {
                winit::window::Theme::Dark
            } else {
                winit::window::Theme::Light
            };
            for cbs in &mut self.window_callbacks {
                for cb in &mut cbs.on_theme_changed {
                    cb(theme);
                }
            }
        }
        if let Some(reason) = exit_reason {
            // 用户退出收尾钩子：**必须早于 ack**。ack 一发出 supervisor 就返回、
            // `run_blocking` 就会去 join，钩子还没跑完等于收尾被跳过。
            // 钩子慢只会拖慢退出（supervisor 5s 兜底后照常返回，而 `run_app` 还卡在
            // 这里 —— 进程仍会等它跑完，这正是「收尾没做完不算完」的语义）。
            let hooks = std::mem::take(&mut *self.app.inner.exit_hooks.lock());
            fire_exit_hooks(hooks, reason);
            crate::app::exit_log(&format!(
                "about_to_wait: exit_rx hits={} reason={:?} → ack + event_loop.exit() + self-wake",
                exit_hits, reason
            ));
            let _ = self.exit_ack_tx.send(());
            event_loop.exit();
            // winit 0.30 Windows 的 `exit()` 只是置原子标志、不唤醒等待者，而主循环的
            // 退出检查点全在 `wait_for_messages` 返回之后（`ControlFlow::Wait` 下无限 park）。
            // 无焦点零事件时 park 永不返回 → `run_app` 永不返回。exit 后自己再发一次 wake，
            // 把 MsgWait 叫醒去检查标志；有后续事件时这条 wake 是多余但无害的。
            // （若循环已退，send 失败，无害。）
            if let Some(proxy) = self.wake_proxy.as_ref() {
                match proxy.send_event(()) {
                    Ok(()) => crate::app::exit_log("about_to_wait: self-wake ok"),
                    Err(_) => crate::app::exit_log("about_to_wait: self-wake FAILED"),
                }
            }
        } else {
            event_loop.set_control_flow(winit::event_loop::ControlFlow::Wait);
        }
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(handle) = self.handle_for(window_id) else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => {
                self.request_close(handle, crate::window::CloseSource::User);
            }
            WindowEvent::Resized(size) => {
                if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                    for cb in &mut cbs.on_resized {
                        cb(size);
                    }
                }
                self.send(WinitEvent::Resized {
                    handle,
                    width: size.width,
                    height: size.height,
                });
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Some(entry) = self.window_scale.get_mut(&handle) {
                    // 只更新实时 scale_factor；`dpi_override` 设了之后有效值固定不动
                    // （vireo 的「逻辑==物理」模型，见 dpi.rs）。
                    entry.0 = scale_factor;
                }
                self.send(WinitEvent::ScaleFactorChanged {
                    handle,
                    scale: scale_factor,
                });
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.send(WinitEvent::CursorMoved {
                    handle,
                    x: position.x,
                    y: position.y,
                });
            }
            WindowEvent::KeyboardInput {
                event: key_event, ..
            } => {
                if let Some(mapped) = crate::input::map_key_event(&key_event) {
                    if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                        if mapped.state.is_pressed() {
                            for cb in &mut cbs.on_key_down {
                                cb(&mapped);
                            }
                        } else {
                            for cb in &mut cbs.on_key_up {
                                cb(&mapped);
                            }
                        }
                    }
                    self.send(WinitEvent::KeyboardInput {
                        handle,
                        event: mapped,
                    });
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = state == winit::event::ElementState::Pressed;
                if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                    let evt = crate::input::MouseButtonEvent { button, state };
                    if pressed {
                        for cb in &mut cbs.on_mouse_down {
                            cb(&evt);
                        }
                    } else {
                        for cb in &mut cbs.on_mouse_up {
                            cb(&evt);
                        }
                    }
                }
                self.send(WinitEvent::MouseInput {
                    handle,
                    button,
                    pressed,
                });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let delta = crate::input::map_scroll_delta(delta);
                if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                    let evt = crate::input::MouseScrollEvent { delta };
                    for cb in &mut cbs.on_scroll {
                        cb(&evt);
                    }
                }
                self.send(WinitEvent::MouseWheel { handle, delta });
            }
            WindowEvent::ModifiersChanged(state) => {
                let modifiers = crate::input::map_modifiers(&state.state());
                if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                    for cb in &mut cbs.on_modifiers_changed {
                        cb(modifiers);
                    }
                }
                self.send(WinitEvent::ModifiersChanged { handle, modifiers });
            }
            WindowEvent::Focused(focused) => {
                if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                    if focused {
                        for c in cbs.on_focus_gained.drain(..) {
                            c();
                        }
                    } else {
                        for c in cbs.on_focus_lost.drain(..) {
                            c();
                        }
                    }
                }
                self.send(WinitEvent::Focused { handle, focused });
            }
            WindowEvent::CursorEntered { .. } => {
                if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                    for c in cbs.on_cursor_entered.drain(..) {
                        c();
                    }
                }
                self.send(WinitEvent::CursorEntered { handle });
            }
            WindowEvent::CursorLeft { .. } => {
                if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                    for c in cbs.on_cursor_left.drain(..) {
                        c();
                    }
                }
                self.send(WinitEvent::CursorLeft { handle });
            }
            WindowEvent::Touch(touch) => {
                // winit 的 `Touch::location` 是**物理像素**；`TouchEvent` 文档
                // 承诺逻辑坐标，必须除以有效 scale。原先硬编码 1.0，
                // 在所有 scale≠1 的平台都给错坐标（与轮询路径不一致）。
                let sf = self.effective_scale(handle);
                let mapped = crate::input::map_touch_event(&touch, sf);
                if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                    for cb in &mut cbs.on_touch {
                        cb(&mapped);
                    }
                }
                self.send(WinitEvent::Touch {
                    handle,
                    event: mapped,
                });
            }
            WindowEvent::Ime(ime) => {
                if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                    for cb in &mut cbs.on_ime {
                        cb(&ime);
                    }
                }
            }
            WindowEvent::DroppedFile(path) => {
                if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                    for cb in &mut cbs.on_file_dropped {
                        cb(&path);
                    }
                }
            }
            WindowEvent::HoveredFile(path) => {
                if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                    for cb in &mut cbs.on_file_hovered {
                        cb(&path);
                    }
                }
            }
            WindowEvent::HoveredFileCancelled => {
                if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                    for c in cbs.on_file_hover_cancelled.drain(..) {
                        c();
                    }
                }
            }
            WindowEvent::Moved(position) => {
                if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                    for cb in &mut cbs.on_moved {
                        cb(position);
                    }
                }
            }
            WindowEvent::ThemeChanged(theme) => {
                if let Some(cbs) = self.window_callbacks.get_mut(handle) {
                    for cb in &mut cbs.on_theme_changed {
                        cb(theme);
                    }
                }
            }
            WindowEvent::RedrawRequested => {}
            _ => {}
        }
    }
}

/// 启动 winit 事件循环（OS 主线程）。由 [`App::run_entry`] 调用。
pub(crate) fn run_blocking(
    app: App,
    channels: RunChannels,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    #[cfg(not(target_os = "android"))]
    let event_loop = EventLoop::new().unwrap();
    #[cfg(target_os = "android")]
    let event_loop = {
        use winit::platform::android::EventLoopBuilderExtAndroid;
        // `AndroidApp` 是进程级单例，已由 `#[vireo::main]` 展开的 `android_main`
        // 存进 `ANDROID_APP`。这里 clone 一份交给 winit（winit 只读不消费），
        // 原值要留着 —— `platform::android::WindowExtAndroid` 的 JNI 在运行期
        // 还要 clone 给每个 `VireoWindow`。
        let android_app = super::android_app().cloned().expect(
            "on Android, AndroidApp must already be stored by #[vireo::main]'s android_main \
             (if it is missing, the process never went through android_main)",
        );
        EventLoop::builder()
            .with_android_app(android_app)
            .build()
            .unwrap()
    };
    let _ = app.event_loop_proxy.set(event_loop.create_proxy());

    let default_icon = app.default_icon.lock().take();
    let instance = app.instance.lock().clone().expect("instance already taken");
    app.handle_to_id.lock().clear();
    app.windows.lock().clear();

    let gpu_for_runner = app.gpu.clone();
    // runner 需要 App 句柄来在退出时取 `App::on_exit` 的钩子表（见 `Runner::app`）。
    let app_for_runner = app.clone();
    // 事件循环退出后用它等 loop 线程收尾（`wait_loop_threads_settle`）。
    let app_for_tail = app.clone();
    let wake_proxy = app.event_loop_proxy.get().cloned();
    let device_lost = app.device_lost.clone();
    let device_lost_super = device_lost.clone();

    let supervisor = std::thread::Builder::new()
        .name("vireo-supervisor".into())
        .spawn(move || {
            supervisor_loop(
                app,
                channels.event_rx,
                channels.supervisor_event_tx,
                channels.frame_style_tx,
                channels.aspect_ratio_tx,
                channels.nc_tx,
                channels.close_tx,
                channels.exit_tx,
                channels.exit_ack_rx,
                0usize,
                device_lost_super,
            )
        })
        .expect("failed to spawn supervisor thread");

    event_loop
        .run_app(&mut Runner {
            event_tx: channels.event_tx,
            cb_rx: channels.cb_rx,
            exit_rx: channels.exit_rx,
            exit_ack_tx: channels.exit_ack_tx,
            wake_proxy,
            frame_style_rx: channels.frame_style_rx,
            aspect_ratio_rx: channels.aspect_ratio_rx,
            nc_rx: channels.nc_rx,
            create_rx: channels.create_rx,
            close_rx: channels.close_rx,
            hwnds: Vec::new(),
            id_to_handle: FxHashMap::default(),
            window_scale: FxHashMap::default(),
            window_callbacks: Vec::new(),
            default_icon,
            instance,
            gpu: gpu_for_runner,
            app: app_for_runner,
            created: false,
            resumed_fired: false,
        })
        .unwrap();

    // event loop 已经退了，但 loop 线程可能还在跑它们自己的收尾（`App::on_exit_render`）。
    //
    // 为什么必须等：末窗关闭 / 设备丢失这两条路径下 supervisor 一看到 `all_closed` /
    // `device_lost` 就发退出信号，**不等 loop 结束**（否则一个卡在用户代码里的循环
    // 能把进程永远挂住）。而 `run_entry` 一返回、用户 `main` 一返回，进程退出会把
    // 还在收尾的 loop 线程连同钩子一起杀掉 —— 实测同一份代码两次跑，钩子一次跑到、
    // 一次被吞掉。这里补一个**有界**等待（2s，与关窗握手同一数量级）：正常情况几毫秒
    // 就等到，异常情况超时放行，绝不把退出拖成永久挂起。
    wait_loop_threads_settle(&app_for_tail, std::time::Duration::from_secs(2));

    match supervisor.join() {
        Ok(()) => Ok(()),
        Err(payload) => Err(panic_payload_to_string(payload).into()),
    }
}

/// 等所有 loop 线程把 `state.done` 置位（= `App::on_exit_render` 已跑完），有界超时。
///
/// 没有可用的 condvar（`LoopHandleState` 的 waker 只服务 `ThreadHandle::await` 的
/// future），所以用 1ms 轮询；这条路径每进程只走一次、且通常在几毫秒内结束。
fn wait_loop_threads_settle(app: &App, timeout: std::time::Duration) {
    let states: Vec<Arc<crate::thread::LoopHandleState>> = app.loop_states.lock().clone();
    if states.is_empty() {
        return;
    }
    let start = std::time::Instant::now();
    loop {
        if states.iter().all(|s| s.done.load(Ordering::Acquire)) {
            crate::app::exit_log("loop threads settled before process exit");
            return;
        }
        if start.elapsed() >= timeout {
            crate::app::exit_log(&format!(
                "loop threads still running after {:?}; exiting anyway (on_exit_render may be skipped)",
                timeout
            ));
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[cfg(test)]
mod callback_slot_tests {
    use super::{MAX_CALLBACK_SLOTS, ensure_callback_slot};

    /// 核心回归：`app.on_*(idx, ..)` 写在 `app.window()` 之后但**窗口尚未创建**时
    /// （即回调先于建窗到达），槽必须被建出来而不是被静默丢弃。
    ///
    /// 这不是理论场景 —— Android 跨线程入口下 `App::window()` 走 `create_tx`、
    /// `on_*` 走 `cb_tx`，两个独立 channel 无顺序保证，实测必现。
    #[test]
    fn slot_is_created_when_callback_arrives_before_window() {
        let mut slots: Vec<crate::input::InputCallbacks> = Vec::new();
        assert_eq!(slots.len(), 0, "窗口还没建，此刻无槽");
        assert!(ensure_callback_slot(&mut slots, 0), "建槽应成功");
        assert_eq!(slots.len(), 1, "必须为 handle 0 建出槽");
        assert!(slots.get_mut(0).is_some());
    }

    #[test]
    fn slot_sparse_handle_resizes_to_cover_it() {
        let mut slots: Vec<crate::input::InputCallbacks> = Vec::new();
        assert!(ensure_callback_slot(&mut slots, 5));
        assert_eq!(slots.len(), 6, "中间的空槽也要建出来（Vec 按 index 寻址）");
    }

    /// 已有槽**不能**重建 —— 否则会把已注册进去的回调清空
    /// （`create_window` 与 drain 都会调它，重复调用是常态）。
    #[test]
    fn existing_slot_is_not_recreated() {
        let mut slots: Vec<crate::input::InputCallbacks> = Vec::new();
        assert!(ensure_callback_slot(&mut slots, 0));
        // 假装有回调被 append 进去（这里只放一个可比较的标记：Vec 里的空回调无法区分，
        // 所以改为断言「第二次调用后长度不变」，配合下一条的长度语义测试）。
        let len_after_first = slots.len();
        assert!(ensure_callback_slot(&mut slots, 0));
        assert_eq!(slots.len(), len_after_first, "重复建槽不得扩容或截断");
        // 已经能寻址到 0 号槽，且更小的 handle 同样命中已有区间。
        assert!(ensure_callback_slot(&mut slots, 0));
    }

    /// 无效 WindowIndex（用户手传一个从未分配的 index）不得撑爆内存。
    #[test]
    fn oversized_handle_is_rejected_without_allocating() {
        let mut slots: Vec<crate::input::InputCallbacks> = Vec::new();
        assert!(
            !ensure_callback_slot(&mut slots, MAX_CALLBACK_SLOTS),
            "越界 handle 必须返回 false 让调用方丢弃"
        );
        assert_eq!(slots.len(), 0, "被拒的 handle 不能留下任何分配");

        let huge = usize::MAX / 2;
        assert!(!ensure_callback_slot(&mut slots, huge));
        assert_eq!(slots.len(), 0);
    }

    #[test]
    fn handle_exactly_at_cap_is_rejected_but_below_passes() {
        let mut slots: Vec<crate::input::InputCallbacks> = Vec::new();
        assert!(ensure_callback_slot(&mut slots, MAX_CALLBACK_SLOTS - 1));
        assert!(!ensure_callback_slot(&mut slots, MAX_CALLBACK_SLOTS));
    }
}

#[cfg(test)]
mod absorb_callbacks_tests {
    use super::absorb_callbacks;
    use crate::input::InputCallbacks;

    /// 核心回归：`on_closing` 必须真的被搬进槽里。
    ///
    /// 这条曾经在加字段时漏掉过 —— drain 列表是手写的逐字段 `append`，漏一行等于
    /// 该回调**静默丢失**（`reg` 随本轮循环 drop，零日志）。现在 `absorb_callbacks`
    /// 用穷举解构拿到编译期兜底，这个测试盯住"至少有一项真的搬过去了"。
    #[test]
    fn on_closing_is_moved_into_the_slot() {
        let mut reg = InputCallbacks::default();
        reg.on_closing.push(Box::new(|| {}));

        let mut slot = InputCallbacks::default();
        absorb_callbacks(&mut slot, &mut reg);

        assert_eq!(slot.on_closing.len(), 1, "on_closing 必须进槽");
        assert!(reg.on_closing.is_empty(), "搬完源必须被清空（防重复触发）");
    }

    /// 否决钩子同理（它是 `FnMut`，泄漏更隐蔽：注册成功但永远不触发）。
    #[test]
    fn close_veto_is_moved_into_the_slot() {
        let mut reg = InputCallbacks::default();
        reg.on_close_requested
            .push(Box::new(|_| crate::window::CloseAction::Allow));

        let mut slot = InputCallbacks::default();
        absorb_callbacks(&mut slot, &mut reg);

        assert_eq!(slot.on_close_requested.len(), 1);
        assert!(reg.on_close_requested.is_empty());
    }

    /// 输入类回调也要一起搬（回归：别把老字段漏在解构里）。
    #[test]
    fn input_callbacks_are_moved_too() {
        let mut reg = InputCallbacks::default();
        reg.on_key_down.push(Box::new(|_| {}));
        reg.on_resized.push(Box::new(|_| {}));

        let mut slot = InputCallbacks::default();
        absorb_callbacks(&mut slot, &mut reg);

        assert_eq!(slot.on_key_down.len(), 1);
        assert_eq!(slot.on_resized.len(), 1);
        assert!(reg.on_key_down.is_empty());
        assert!(reg.on_resized.is_empty());
    }
}

#[cfg(test)]
mod close_veto_tests {
    use super::close_veto_allows;
    use crate::input::InputCallbacks;
    use crate::window::{CloseAction, CloseSource};

    fn with_vetos(vetos: Vec<Box<dyn FnMut(CloseSource) -> CloseAction>>) -> InputCallbacks {
        let mut cbs = InputCallbacks::default();
        cbs.on_close_requested = vetos;
        cbs
    }

    /// 绝大多数窗口没注册任何许可钩子 —— 必须无脑放行（X 的默认行为不能变）。
    #[test]
    fn empty_veto_table_allows() {
        assert!(close_veto_allows(
            &mut InputCallbacks::default(),
            CloseSource::User
        ));
    }

    /// 关窗来源必须原样送达钩子 —— 「点 X 要问、程序化退出不问」全靠它区分。
    #[test]
    fn source_is_forwarded() {
        for src in [CloseSource::User, CloseSource::Programmatic] {
            let seen = std::sync::Arc::new(parking_lot::Mutex::new(None));
            let s = seen.clone();
            assert!(close_veto_allows(
                &mut with_vetos(vec![Box::new(move |src| {
                    *s.lock() = Some(src);
                    CloseAction::Allow
                })]),
                src
            ));
            assert_eq!(*seen.lock(), Some(src));
        }
    }

    /// 返回 Cancel = 否决；这是本 feature 的全部意义所在。
    #[test]
    fn single_cancel_denies() {
        assert!(!close_veto_allows(
            &mut with_vetos(vec![Box::new(|_src| CloseAction::Cancel)]),
            CloseSource::User
        ));
    }

    /// 多个钩子全部同意才关 —— 少一个同意就不关（防「后注册的覆盖前者」）。
    #[test]
    fn all_must_agree() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let c1 = calls.clone();
        let c2 = calls.clone();
        assert!(!close_veto_allows(
            &mut with_vetos(vec![
                Box::new(|_src| CloseAction::Allow),
                Box::new(move |_src| {
                    c1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    CloseAction::Cancel
                }),
                Box::new(move |_src| {
                    c2.fetch_add(100, std::sync::atomic::Ordering::SeqCst);
                    CloseAction::Allow
                }),
            ]),
            CloseSource::User
        ));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "遇 Cancel 必须短路：第三个钩子不得被调用（否则它可能弹第二次确认框）"
        );
    }

    /// 单个钩子被调用**恰好一次**（否决不是事件订阅，不能重复触发）。
    #[test]
    fn veto_called_once_per_request() {
        let n = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let c = n.clone();
        assert!(close_veto_allows(
            &mut with_vetos(vec![Box::new(move |_src| {
                c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                CloseAction::Allow
            })]),
            CloseSource::Programmatic
        ));
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// 钩子 panic 按「放行」处理（fail-open）：不能让 bug 变成「窗口关不掉」。
    #[test]
    fn panicking_veto_allows() {
        assert!(
            close_veto_allows(
                &mut with_vetos(vec![Box::new(|_src| panic!("boom"))]),
                CloseSource::User
            ),
            "panic 必须 fail-open —— fail-closed 会让窗口永久无法关闭"
        );
    }

    /// panic 之后仍要继续跑后面的钩子（panic 不是否决票）。
    #[test]
    fn panicking_veto_does_not_stop_later_vetos() {
        let n = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let c = n.clone();
        assert!(!close_veto_allows(
            &mut with_vetos(vec![
                Box::new(|_src| panic!("boom")),
                Box::new(move |_src| {
                    c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    CloseAction::Cancel
                }),
            ]),
            CloseSource::User
        ));
        assert_eq!(
            n.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "panic 的那条被跳过，后面那条仍要执行"
        );
    }
}

#[cfg(test)]
mod exit_hook_tests {
    use super::fire_exit_hooks;
    use crate::app::ExitReason;

    fn recorder() -> (
        std::sync::Arc<parking_lot::Mutex<Vec<&'static str>>>,
        impl Fn(&'static str) -> Box<dyn FnOnce(ExitReason) + Send>,
    ) {
        let log = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let l = log.clone();
        (log, move |tag: &'static str| {
            let l = l.clone();
            Box::new(move |_r: ExitReason| l.lock().push(tag)) as Box<dyn FnOnce(ExitReason) + Send>
        })
    }

    /// 全部钩子都要跑，且**按注册顺序**（落盘顺序对收尾有语义）。
    #[test]
    fn hooks_run_in_registration_order() {
        let (log, mk) = recorder();
        fire_exit_hooks(vec![mk("a"), mk("b"), mk("c")], ExitReason::MainReturned);
        assert_eq!(*log.lock(), vec!["a", "b", "c"]);
    }

    /// 退出原因必须原样送到每个钩子手里。
    #[test]
    fn reason_is_forwarded() {
        let got = std::sync::Arc::new(parking_lot::Mutex::new(None));
        let g = got.clone();
        fire_exit_hooks(
            vec![Box::new(move |r| *g.lock() = Some(r))],
            ExitReason::DeviceLost,
        );
        assert_eq!(*got.lock(), Some(ExitReason::DeviceLost));
    }

    /// 单条 panic 不能掀掉整条退出流程（后面的钩子照跑）——
    /// 否则一个用户 bug 就会复现「窗口没了、进程不退、exe 被锁」。
    #[test]
    fn panicking_hook_does_not_stop_the_rest() {
        let (log, mk) = recorder();
        fire_exit_hooks(
            vec![Box::new(|_r| panic!("boom")), mk("after")],
            ExitReason::MainPanicked,
        );
        assert_eq!(*log.lock(), vec!["after"]);
    }

    /// 空表 = 没注册，纯 no-op（绝大多数程序的路径）。
    #[test]
    fn empty_table_is_noop() {
        fire_exit_hooks(Vec::new(), ExitReason::AllWindowsClosed);
    }
}

#[cfg(test)]
mod composite_alpha_tests {
    use super::composite_alpha_mode;
    use wgpu::CompositeAlphaMode as A;

    /// 引擎产物是预乘 alpha → 后端支持时必须选 `PreMultiplied`。
    /// 之前优先 `PostMultiplied`，合成器会再乘一次 alpha，半透明会偏暗。
    #[test]
    fn prefers_pre_multiplied_when_transparent() {
        assert_eq!(
            composite_alpha_mode(true, &[A::Auto, A::PostMultiplied, A::PreMultiplied]),
            A::PreMultiplied
        );
    }

    /// 后端只给 `PostMultiplied` 时退到它（近似：偏暗），但不能退成 `Opaque`。
    #[test]
    fn falls_back_to_post_multiplied() {
        assert_eq!(
            composite_alpha_mode(true, &[A::Auto, A::PostMultiplied]),
            A::PostMultiplied
        );
    }

    /// 只有 `Inherit` 时退到它：让平台 WSI 决定合成方式（X11/Wayland 上常见）。
    #[test]
    fn falls_back_to_inherit() {
        assert_eq!(
            composite_alpha_mode(true, &[A::Opaque, A::Inherit]),
            A::Inherit
        );
    }

    /// 连 `PostMultiplied` 都没有 → `Auto`，由 wgpu 决定（通常退化成不透明）。
    #[test]
    fn falls_back_to_auto() {
        assert_eq!(composite_alpha_mode(true, &[A::Auto, A::Opaque]), A::Auto);
    }

    /// 不透明窗口不关心 alpha 列表：永远 `Auto`。
    #[test]
    fn opaque_window_is_auto() {
        assert_eq!(
            composite_alpha_mode(false, &[A::Auto, A::PreMultiplied, A::PostMultiplied]),
            A::Auto
        );
    }
}
