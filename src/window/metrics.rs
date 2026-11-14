/// presented rate 的滑动窗口大小（成功 `queue.present` 的间隔采样数）。
pub(crate) const PRESENT_SAMPLE_CAP: usize = 30;
/// resize 去抖默认值：尺寸**稳定**满此时间才 `surface.configure`。
/// 连续拖动时每帧尺寸都变、去抖永不触发 → 全程不 configure，按旧尺寸持续
/// present（DXGI SCALING_STRETCH 实时拉伸），帧流保持满速、无 27-68ms 卡顿
/// （Vulkan 后端（wgpu 默认）上每次 `surface.configure` 阻塞较重——wgpu-hal Vulkan 会等
/// present queue 排空，DWM 停消费时无限等 → 旧实现拖动即冻屏；DX12 同操作阻塞显著更低）。
/// 用户可经 `VireoWindow::set_resize_debounce` 覆盖。
pub(crate) const DEFAULT_RESIZE_DEBOUNCE: std::time::Duration =
    std::time::Duration::from_millis(100);

/// resize 尺寸漂移容差（物理像素，每轴）。
///
/// 快速拖动窗口边缘缩放松手后，Windows 可能把 `inner_size()` 短暂报成相邻像素
/// 的抖动（约 ±1~2px，持续约 1s）。若按精确比较：
/// - `moved` 每帧都为真 → `pending_resize_at` 永不过期 → debounce 永不触发 →
///   snap 永不执行；
/// - follow-layout 持续把抖动的尺寸写进 camera / 文字 viewport → 画面反复左右
///   拉伸（抽搐）。
///
/// 加此容差后，物理尺寸变化不超过 `RESIZE_DRIFT_EPSILON` 时视为「未移动」：
/// 去抖计时开始老化、松手即一次性 snap；snap 后的小抖动也不再重新触发
/// follow/configure。可调大以更抗抖动（代价：极小尺寸的真实 resize 不再立即
/// 重配，内容做 ≤ 容差的不可见拉伸）。
pub(crate) const RESIZE_DRIFT_EPSILON: u32 = 2;

/// 拖动窗口时的 resize 尺寸刷新策略（`VireoWindow::set_resize_refresh_policy`）。
/// 目标是把「拖动中是否实时跟踪尺寸」的选择权交给用户：每帧/周期刷新在
/// Vulkan 后端（wgpu 默认）上每次 `surface.configure` 都要阻塞等 present queue 排空
/// （实测 ~50-80ms），会明显掉帧，但能实时看到新布局；DX12 同操作阻塞显著更低。
/// `OnRelease` 全程不卡但内容拉伸到松手。
/// 「松手 snap」的去抖时长由 `VireoWindow::set_resize_debounce` 配置（默认 100ms）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeRefreshPolicy {
    /// 拖动全程不更新（按旧尺寸拉伸 present，帧流满速），松手尺寸稳定满
    /// 去抖时长后一次性 `surface.configure`（snap）。默认。
    OnRelease,
    /// 拖动中**每帧**都 `surface.configure` 实时跟踪尺寸。每次 configure
    /// 阻塞 ~50-80ms，帧率骤降、一顿一顿——给需要拖动时看到真实布局的用户。
    EveryFrame,
    /// 拖动中每满 `interval` 强制 configure 一次（折中；每次同样 ~50ms 级停顿）。
    Periodic(std::time::Duration),
}

/// resize 刷新决策（`VireoWindow::draw` 尺寸同步用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResizeRefresh {
    /// 尺寸未变，或当前策略下不需要 configure。
    None,
    /// 尺寸已**稳定**满 debounce（松手 snap）。
    Stable,
    /// 拖动中按策略实时刷新（每帧或周期性）。
    Live,
}

/// 验证 `set_aspect_ratio` 入参：非正数视为清除（与 `None` 等价）。
pub(crate) fn validate_aspect_ratio(ratio: Option<f64>) -> Option<f64> {
    match ratio {
        Some(r) if r > 0.0 => Some(r),
        _ => None,
    }
}

/// 布局跟随（`layout_follow`）的平滑强度单位：既可按**帧数**也可按**真实时长**表达。
///
/// - `Time(d)`：以采样时间差判断（与刷新率无关）。
/// - `Frames(n)`：以**实际执行跟随**的帧数判断（`VireoWindow` 会按此计数）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowFramesOrTime {
    /// 平滑窗长 / 保持时长按时间：`Duration::ZERO` = 每帧追（= `PerFrame`）。
    Time(std::time::Duration),
    /// 平滑窗宽 / 保持步幅按帧数：`0` = 每帧追（= `PerFrame`）。
    Frames(u32),
}

/// 布局跟随的平滑模式（`VireoWindow::set_layout_follow_smoothing`）。
///
/// `layout_follow` 打开时，窗口尺寸已变但 surface 未重配（拖动中），内容跟随窗口
/// 更新的节奏由这里决定。强度统一用 [`FollowFramesOrTime`] 表达——既可按真实时长
/// （`Time`，与刷新率无关）也可按帧数（`Frames`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowAmount {
    /// 每帧都追到最新尺寸（不平滑）。最跟手，但窗口动得快时画面容易「抖/闪一帧」。
    PerFrame,
    /// 平均窗：camera 目标 = 最近 `amt` 内观察到的窗口尺寸的**均值**。画面连续渐变
    /// 不跳格；`amt` 越小越跟手、越大越平滑（反应越慢）。`0` 退化为 `PerFrame`。
    Average(FollowFramesOrTime),
}

impl Default for FollowAmount {
    /// 默认 `Average(Time(16ms))`：小幅平滑，既不每帧硬追（免抖）也不明显滞后。
    fn default() -> Self {
        FollowAmount::Average(FollowFramesOrTime::Time(std::time::Duration::from_millis(
            16,
        )))
    }
}

/// 尺寸是否需要在 draw 阶段 configure：
/// - 未变化 → `None`；
/// - 稳定满 `debounce` → `Stable`（拖动结束后的 snap，任何策略下都生效）；
/// - `EveryFrame` → 尺寸变化即 `Live`；`Periodic(iv)` → 距上次 configure 满 iv
///   → `Live`；`OnRelease` → 无实时刷新。
pub(crate) fn resize_refresh(
    size_changed: bool,
    stable_since: Option<std::time::Instant>,
    now: std::time::Instant,
    debounce: std::time::Duration,
    policy: ResizeRefreshPolicy,
    last_configure: std::time::Instant,
) -> ResizeRefresh {
    if !size_changed {
        return ResizeRefresh::None;
    }
    if let Some(t) = stable_since
        && now.saturating_duration_since(t) >= debounce
    {
        return ResizeRefresh::Stable;
    }
    match policy {
        // OnRelease：拖动期尺寸持续变化 → 不轮询重配（留待 acquire 的 Outdated 路径处理，
        // 该路径会重配并在本帧直接重绘，见 `draw_frame`）；松手稳定满 debounce → Stable 干净 snap。
        ResizeRefreshPolicy::OnRelease => {}
        ResizeRefreshPolicy::EveryFrame => return ResizeRefresh::Live,
        ResizeRefreshPolicy::Periodic(iv) => {
            if now.saturating_duration_since(last_configure) >= iv {
                return ResizeRefresh::Live;
            }
        }
    }
    ResizeRefresh::None
}

/// 物理尺寸是否「显著」漂移（任一轴超出 `eps` 才算）。快速拖动松手后 Windows
/// 会短暂把 `inner_size()` 报成相邻像素抖动，精确比较会把 ±1~2px 的小抖动当成
/// 真漂移，导致去抖/snap 永不触发、follow 持续跟随抖动（画面抽搐）。
pub(crate) fn size_drifted_beyond(configured: (u32, u32), observed: (u32, u32), eps: u32) -> bool {
    configured.0.abs_diff(observed.0) > eps || configured.1.abs_diff(observed.1) > eps
}

/// 观测值相对锚点（上次显著变化位置）是否「移动」。
///
/// 物理尺寸变化 > `eps` 或 `scale` 变化才算移动（逻辑 = 物理/scale，scale ≥ 1 时
/// 物理在容差内 ⇒ 逻辑必在容差内，故同一 `eps` 即可约束；scale 变化单独比较）。
/// 锚点只在移动时推进（`draw` 里维护）——松手后尺寸在锚点 ±`eps` 内抖动时返回
/// `false`，使去抖计时能老化并触发一次性 snap。
#[allow(clippy::type_complexity)]
pub(crate) fn observed_moved(anchor: (u32, u32, f32), observed: (u32, u32, f32), eps: f32) -> bool {
    anchor.0.abs_diff(observed.0) as f32 > eps
        || anchor.1.abs_diff(observed.1) as f32 > eps
        || anchor.2 != observed.2
}

/// 物理像素尺寸 ÷ 有效缩放 → 逻辑尺寸 (f64)。`scale <= 0` 时原样返回物理值
///（无缩放语义兜底，与 `dpi.rs::pixel_of` 一致）。
#[inline]
pub(crate) fn phys_to_logical(phys: (u32, u32), scale: f64) -> (f64, f64) {
    if scale > 0.0 {
        (phys.0 as f64 / scale, phys.1 as f64 / scale)
    } else {
        (phys.0 as f64, phys.1 as f64)
    }
}

/// 分段耗时（秒），由 [`crate::window::VireoWindow::draw`] 回传。
///
/// 流程（render thread 独占 surface 帧循环）：
/// - `configure_secs`：本帧 `surface.configure`（未 configure 时为 0）
/// - `acquire_secs`：`get_current_texture`（不含此前的尺寸同步与 `surface.configure`）
/// - `prepare_secs`：`prepare_frame`（CPU 剔除/合批/实例上传，**纯 CPU**）
/// - `encode_secs`：创建 encoder + 记录命令 + `finish`（CPU 录制）
/// - `submit_secs`：`queue.submit`（队列满时会阻塞，是"GPU 是否忙"的直接证据）
/// - `present_secs`：`queue.present`
///
/// 注意：**vsync 等待**可能出现在 `acquire_secs`（等 swapchain 空位）或
/// `present_secs`（等上屏），两者之和才代表非计算时间；单段数值不要跨场景比较。
#[derive(Clone, Copy, Debug, Default)]
pub struct DrawTimings {
    /// `surface.configure` 同步耗时；本帧未 configure 时为 0。
    pub configure_secs: f64,
    /// `get_current_texture`：可能阻塞等待 swapchain 空位；不含尺寸同步与
    /// `surface.configure`，后两者发生在此计时区间之前。
    pub acquire_secs: f64,
    /// `prepare_frame`：CPU 剔除 + 合批 + 实例/渐变等 `write_buffer` 上传。
    pub prepare_secs: f64,
    /// 创建 encoder + 记录全部 pass（含自定义回调）+ `finish`；不含 `prepare_frame`。
    pub encode_secs: f64,
    /// `queue.submit`：队列满时阻塞；**不含** present。
    pub submit_secs: f64,
    /// `queue.present`（不含 GPU 执行）。
    pub present_secs: f64,
    /// **GPU 执行时间**：`TIMESTAMP_QUERY` 量到的本帧命令执行时长（秒）。
    ///
    /// - 采样**滞后 1–2 帧**：读回不阻塞（`PollType::Poll`），所以这里是最新一个已完成
    ///   样本，不是本帧的实时值；
    /// - 后端不支持时间戳查询、或样本尚未读回时为 `None`
    ///   （可用 [`crate::gpu::GpuContext::gpu_timings_supported`] 区分"不支持"）；
    /// - 与 `submit_secs` 的区别：那个是"CPU 等队列"，这个是"GPU 真正跑了多久"。
    pub gpu_secs: Option<f64>,
}

/// 一次 [`crate::window::VireoWindow::draw`] 的结果。
#[derive(Clone, Copy, Debug)]
pub struct DrawReport {
    /// 本帧结局（presented / skipped / failed）
    pub outcome: DrawOutcome,
    /// 分段耗时
    pub timings: DrawTimings,
    /// 本帧 present 是否被 vsync 钳制（**实测**）：比较 `acquire_secs + present_secs`
    /// 与 `1/刷新率`，连续 [`THROTTLE_HYSTERESIS`] 帧同向才切换（见 [`throttle_step`]）。
    ///
    /// `false` 表示这帧 present 几乎没阻塞 —— 例如 Windows 上 DWM 判定窗口被遮挡后
    /// DXGI 提前返回（有数百毫秒到一两秒延迟，**与焦点无关**）。此时渲染循环会全速
    /// 空转，在意 CPU 占用的应用应自行限流（`max_fps` 或 `on_frame` 返回 `false`）。
    /// 跳过/失败帧无 present 发生，恒为 `false`。
    pub vsync_throttled: bool,
}

/// 引擎对「本帧是否应该渲染」的建议。引擎只报**已知缓存状态**，不做策略、不 sleep。
/// 用户在 `on_frame` 开头查询，据此决定是否构建渲染内容。
///
/// 状态来自缓存（尺寸 / 上次 draw 结果），由 `refresh_input` / `draw` 推进；用户负责
/// 决定刷新时机，因此读到的是「上次刷新后的状态」（最多滞后约 1 帧）。
///
/// **「有没有被 vsync 钳制」不在这个枚举里**：那是可实测的事实，见
/// [`crate::window::VireoWindow::is_vsync_throttled`]（以及 `DrawReport::vsync_throttled`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderAdvice {
    /// 正常渲染：窗口可见、尺寸有效、未在关闭。
    Render,
    /// 不该渲染：窗口正在关闭 / 0×0 / 被遮挡（`Occluded`）——构建内容会被丢弃。
    /// 用户应跳过构建（返回 `false` 或重建空 batch）。
    Skip,
}

/// 空闲降频是否应该生效（纯函数，便于单测）。
///
/// `off_screen`：上次 draw 的结局是否为"没上屏"（遮挡 / 0×0 / surface stale / 超时）；
/// `minimized`：平台上报的窗口最小化状态。
///
/// 刻意**不**接受"是否聚焦"或"vsync 是否在钳制"：用户主动关掉 vsync 的前台窗口
/// 不该被降频。
pub(crate) fn idle_cap_active(off_screen: bool, minimized: bool) -> bool {
    off_screen || minimized
}

/// 空闲降频与用户上限的合并规则（纯函数）：取**更严**的那个。
///
/// - 空闲降频关闭（`idle == None`）→ 按用户值（含 `None` = 不限制）；
/// - 用户不限制（`user == None`）→ 用空闲上限；
/// - 两者都有 → 取 `min`（用户设 10 就保持 10，设 240 则降到 30）。
pub(crate) fn combine_idle_cap(user: Option<u32>, idle: Option<u32>) -> Option<u32> {
    match (user, idle) {
        (_, None) => user,
        (None, Some(i)) => Some(i),
        (Some(u), Some(i)) => Some(u.min(i)),
    }
}

/// 判定「present 是否被 vsync 钳制」需要连续多少帧同向证据才切换状态。
pub(crate) const THROTTLE_HYSTERESIS: i32 = 8;

/// 单帧「是否被 vsync 钳制」的滞回步进（纯函数，便于单测）。
///
/// `block` = `acquire_secs + present_secs`（等 swapchain 空位 + present 阻塞的总时长）；
/// `period` = 1 / 显示器刷新率。
///
/// - 被钳制时两者之和应接近 `period`（一直在等 vblank），取 `0.5 × period` 作证据阈值，
///   容忍调度抖动；
/// - 只有连续 [`THROTTLE_HYSTERESIS`] 帧同向证据才切换，避免偶发长/短帧导致抖动；
/// - `period` 非法或 `block` 非有限值时不改变状态。
pub(crate) fn throttle_step(block: f64, period: f64, streak: i32, throttled: bool) -> (i32, bool) {
    if !(period > 0.0) || !block.is_finite() {
        return (streak, throttled);
    }
    let evidence = block >= 0.5 * period;
    if evidence == throttled {
        // 与现状同向：不需要切换，计数清零（抖动不累积）。
        return (0, throttled);
    }
    // 计数「连续反向证据」：>0 表示在朝「被钳制」积累，<0 表示在朝「未钳制」积累。
    // 方向一变就重新计数——否则正负相互抵消，滞回形同虚设。
    let dir: i32 = if evidence { 1 } else { -1 };
    let streak = if streak.signum() == dir {
        streak + dir
    } else {
        dir
    };
    if streak.abs() >= THROTTLE_HYSTERESIS {
        (0, evidence)
    } else {
        (streak, throttled)
    }
}

/// 一次 [`crate::window::VireoWindow::draw`] 的结局。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawOutcome {
    /// 已 acquire → submit → present 完成一帧。
    /// `suboptimal` 原样报告 wgpu 的 surface acquire 状态；它只表示当前 surface
    /// 对 swapchain 而言不是最优状态，不是规范的 resize/拉伸/拖动状态信号。
    Presented { suboptimal: bool },
    /// 本帧被跳过（未 acquire / 未 present）。
    Skipped(DrawSkipReason),
    /// GPU 设备丢失，应用应终止。
    Failed(DrawFailure),
}

/// 本帧被跳过的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawSkipReason {
    /// 窗口为 0×0（如最小化）——本次 draw 不 acquire。
    /// 这只跳过当前帧，不负责限制调用方渲染循环的 CPU 频率。
    ZeroSized,
    /// `get_current_texture` 超时，稍后重试。
    Timeout,
    /// 窗口被遮挡/最小化，重开后再画。
    Occluded,
    /// surface 过期（`Outdated`），已重配，本帧跳过。
    SurfaceReconfigured,
    /// surface 已知死亡（winit `Suspended` 之后、`Resumed` 之前）：本帧未碰
    /// surface 直接跳过，`Resumed` 后首帧重建。移动端切后台/盖选择器时出现。
    SurfaceStale,
    /// 窗口正在关闭，不绘制。
    Closing,
}

/// 不可恢复的帧失败。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawFailure {
    /// GPU 设备丢失，surface 与全部 GPU 资源失效。
    DeviceLost,
}

/// 构造「本帧跳过」的 [`DrawReport`]。
pub(crate) fn skip_report(reason: DrawSkipReason) -> DrawReport {
    DrawReport {
        outcome: DrawOutcome::Skipped(reason),
        timings: DrawTimings::default(),
        vsync_throttled: false,
    }
}

/// 滑动窗口平均频率（样本/总时长）。空窗口或总时长非正返回 0。
pub(crate) fn sliding_rate(samples: &[f64]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().sum();
    if sum > 0.0 {
        samples.len() as f64 / sum
    } else {
        0.0
    }
}

/// 空转抑制的纯决策（相位锁）。给定当前时刻 `now`、上一次算出的 `pacing_deadline`
/// 与上限 `max_fps`，返回 `(新的 pacing_deadline, 本次应 sleep 的时长)`。
/// 推进规则：
///   - 未设上限 / fps=0 → `(None, None)`（不限制）。
///   - 本帧已落后于 deadline（`deadline <= now`，说明 work 已经占满 stride）→
///     **不睡**（`None`），只把 deadline 重锚到 `now+stride`。「落后不追赶」。
///     关键：此刻 work 已耗尽目标间隔，再多睡一整格就是「work+stride」超帧，
///     实测 60fps→48、30fps→25。cap 只在「跑太快」时补觉，跑慢了不加倍等。
///   - 还有剩余时间（`deadline > now`）→ 睡 `deadline-now`，下次推到 `deadline+stride`。
///     `(Some(d+stride), Some(d-now))`。
pub(crate) fn pac_advance(
    now: std::time::Instant,
    deadline: Option<std::time::Instant>,
    max_fps: Option<u32>,
) -> (Option<std::time::Instant>, Option<std::time::Duration>) {
    let stride = match max_fps {
        Some(f) if f > 0 => std::time::Duration::from_secs_f64(1.0 / f as f64),
        _ => return (None, None),
    };
    match deadline {
        Some(d) if d > now => (Some(d + stride), Some(d - now)),
        _ => (Some(now + stride), None),
    }
}

/// resize 拖动期间把用户帧率上限压到显示器刷新率（acquire 失去 vsync 节流时
/// 防空转）。`user` 为 `Some(u)` → `min(u, hz)`；`None`（用户不限制）→ 也压到
/// `hz`（与 `set_max_fps` 解耦，见 [`drag_cap_effective`]）。`hz` 下限 1 防除零。
/// `drag_refresh_mhz` 是 winit 返回的 milli-Hz（120Hz → 120_000），必须转 Hz 再比，
/// 否则 `min(240, 120_000) = 240`，cap 永远压不下去。
pub(crate) fn drag_effective_cap(user: Option<u32>, drag_refresh_mhz: u32) -> Option<u32> {
    let hz = mhz_to_hz(drag_refresh_mhz).max(1);
    Some(match user {
        Some(u) => u.min(hz),
        None => hz,
    })
}

/// 拖动期帧率上限的最终决策：`drag_cap` 开启（默认）→ 压到显示器刷新率
/// （`user=None` 也压，与 `set_max_fps` 解耦）；关闭 → 原样返回 `user`。
pub(crate) fn drag_cap_effective(
    user: Option<u32>,
    drag_cap: bool,
    drag_refresh_mhz: u32,
) -> Option<u32> {
    if drag_cap {
        drag_effective_cap(user, drag_refresh_mhz)
    } else {
        user
    }
}

/// 把 winit `refresh_rate_millihertz()` 的 milli-Hz 转成 Hz（四舍五入）。
/// 单位不匹配会导致 `min(240, 120_000) = 240`，cap 永远压不下去。
pub(crate) fn mhz_to_hz(millihertz: u32) -> u32 {
    (millihertz + 500) / 1000
}

#[cfg(test)]
mod idle_tests {
    use super::idle_cap_active;

    #[test]
    fn off_screen_or_minimized_triggers() {
        assert!(idle_cap_active(true, false), "遮挡/0×0/stale 应触发");
        assert!(idle_cap_active(false, true), "最小化应触发");
        assert!(idle_cap_active(true, true));
    }

    use super::combine_idle_cap;

    #[test]
    fn idle_never_raises_user_cap() {
        assert_eq!(combine_idle_cap(Some(240), Some(30)), Some(30), "按更严");
        assert_eq!(
            combine_idle_cap(Some(10), Some(30)),
            Some(10),
            "用户更严则保持"
        );
        assert_eq!(
            combine_idle_cap(None, Some(30)),
            Some(30),
            "用户不限→空闲兜底"
        );
        assert_eq!(
            combine_idle_cap(Some(240), None),
            Some(240),
            "空闲关闭→原样"
        );
        assert_eq!(combine_idle_cap(None, None), None, "都关→不限制");
    }

    /// 可见且正常上屏时**不**触发——即便用户关了 vsync 在跑满速。
    #[test]
    fn visible_window_never_throttled() {
        assert!(!idle_cap_active(false, false));
    }
}

#[cfg(test)]
mod throttle_tests {
    use super::{THROTTLE_HYSTERESIS, throttle_step};

    const PERIOD_60: f64 = 1.0 / 60.0; // ≈16.67ms

    /// 未达到滞回帧数前不切换状态。
    #[test]
    fn no_switch_before_hysteresis() {
        let (streak, throttled) = (0, true);
        // 连续 7 帧"没被钳制"的证据，仍应保持 throttled
        let (s, th) = (0..THROTTLE_HYSTERESIS - 1).fold((streak, throttled), |(s, th), _| {
            throttle_step(0.001, PERIOD_60, s, th)
        });
        assert!(th, "未达滞回阈值不应切换");
        assert_eq!(s, -(THROTTLE_HYSTERESIS - 1));
    }

    /// 达到滞回帧数后切换到"未被钳制"。
    #[test]
    fn switches_to_unthrottled_after_hysteresis() {
        let mut s = 0;
        let mut th = true;
        for _ in 0..THROTTLE_HYSTERESIS {
            let (ns, nth) = throttle_step(0.001, PERIOD_60, s, th);
            s = ns;
            th = nth;
        }
        assert!(
            !th,
            "连续 {} 帧无阻塞后应判定为未被钳制",
            THROTTLE_HYSTERESIS
        );
        assert_eq!(s, 0, "切换后 streak 归零");
    }

    /// 被钳制方向的证据同样需要滞回。
    #[test]
    fn switches_back_to_throttled() {
        let mut s = 0;
        let mut th = false;
        for _ in 0..THROTTLE_HYSTERESIS {
            let (ns, nth) = throttle_step(PERIOD_60 * 0.9, PERIOD_60, s, th);
            s = ns;
            th = nth;
        }
        assert!(th, "present 阻塞接近 1/刷新率 时应判定为被钳制");
    }

    /// 反向证据会清零 streak（抖动不累积）。
    #[test]
    fn conflicting_evidence_resets_streak() {
        let (s, th) = throttle_step(0.001, PERIOD_60, 3, true);
        assert!(th, "两帧证据不足以切换");
        assert_eq!(s, -1, "反向证据从 +3 直接变为 -1（上一帧归零后重新计数）");
    }

    /// 阈值取 0.5×period：正好一半以下算"没被钳制"。
    #[test]
    fn threshold_is_half_period() {
        let half = PERIOD_60 * 0.5;
        // 恰好等于阈值 → 算被钳制（evidence = block >= 0.5*period）
        let mut s = 0;
        let mut th = false;
        for _ in 0..THROTTLE_HYSTERESIS {
            let (ns, nth) = throttle_step(half, PERIOD_60, s, th);
            s = ns;
            th = nth;
        }
        assert!(th);
        // 略低于阈值 → 不算
        let mut s = 0;
        let mut th = true;
        for _ in 0..THROTTLE_HYSTERESIS {
            let (ns, nth) = throttle_step(half * 0.99, PERIOD_60, s, th);
            s = ns;
            th = nth;
        }
        assert!(!th);
    }

    /// 非法 period / 非有限 block 不改变状态。
    #[test]
    fn degenerate_inputs_keep_state() {
        assert_eq!(throttle_step(0.001, 0.0, 2, true), (2, true));
        assert_eq!(throttle_step(f64::NAN, PERIOD_60, 4, false), (4, false));
        assert_eq!(
            throttle_step(f64::INFINITY, PERIOD_60, -3, true),
            (-3, true)
        );
    }
}
