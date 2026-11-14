use rustc_hash::FxHashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::area::{Area, AreaGeom, effective_area};
use crate::color::Color;
use crate::gpu::{
    ClockIndex, GeoInstance, GeoVertex, InstanceData, MaterialTarget, ParticleInstance,
    ShapeVertexLayout, Vertex,
};
use crate::material::Material;
use crate::math::{
    Pos, Rect, Transform, UvRect, affine_rect_bounds, mul_affine_cols,
    seed_identity_transform_table, transform_key,
};
use crate::text::{TextDef, TextEntryList};

use super::{
    BatchEncodeCtx, BatchEncodeInfo, BatchOverride, ClipPath, DrawEvent, GeoTemplate,
    OrderedShapeSegment, ShapeStats,
};

/// 子 batch 从父继承哪些画笔 / 裁切行为。
///
/// 挂在子上：`child.inherit = …`，再 `parent.push_child(child)`。
/// 画笔类标志（`transform` / `color` / `sdf_feather` / `uv`）在 **`push_child` 时**写入子侧；
/// `clipped` 在 **`Renderer::draw` 时**决定是否测祖先 stencil。
///
/// # 字段
///
/// | 字段 | 默认（`NONE`） | 效果 |
/// |------|:--------------:|------|
/// | `transform` | false | 整棵子树 `transform_table` + 画笔 transform **左乘**父矩阵 |
/// | `color` | false | 子画笔色 = 父色（**已生成**顶点颜色不变） |
/// | `sdf_feather` | false | 子 `sdf_feather` = 父值 |
/// | `uv` | false | 子 `uv` = 父值 |
/// | `clipped` | **true** | 祖先有 mask 时测 stencil；`false` 可画出裁切区外 |
///
/// 不含「相对父包围盒左上角」的局部坐标。
///
/// # 与 `clips_children` 的分工
///
/// - 父 [`DrawBatch::clips_children`]` = true`：父几何 **写** stencil mask
/// - 子 `inherit.clipped`：是否 **测** 该 mask（默认 true）
///
/// 同一父下可混用 clipped / unclipped 多个子。
///
/// # 预设与链式开关
///
/// ```
/// use vireo::prelude::*;
///
/// // 预设
/// let _ = InheritFromParent::NONE;      // 不继承画笔，仍参与裁切
/// let _ = InheritFromParent::TRANSFORM; // 仅 transform
/// let _ = InheritFromParent::ALL;       // 画笔全开 + clipped
///
/// // 链式：开 / 关 成对
/// let a = InheritFromParent::NONE.color().sdf_feather();
/// let b = InheritFromParent::ALL.no_color().unclipped();
/// let c = InheritFromParent::TRANSFORM.unclipped();
/// assert!(a.color && a.sdf_feather && a.clipped);
/// assert!(!b.color && !b.clipped && b.transform);
/// assert!(c.transform && !c.clipped);
/// ```
///
/// # 基本用法
///
/// ```
/// use vireo::prelude::*;
///
/// let mut parent = DrawBatch::new();
/// parent.sdf_feather = Some(1.0);
/// parent.set_color(ORANGE);
/// parent.set_position(100.0, 80.0);
/// parent.set_deg(15.0);
/// parent.clips_children = true;
/// draw_rounded_rect(&mut parent, -40.0, -40.0, 80.0, 80.0, 12.0, Some(GRAY));
///
/// // 子：局部坐标；跟父转；测裁切
/// let mut child = DrawBatch::new();
/// child.inherit = InheritFromParent::TRANSFORM;
/// draw_rectangle(&mut child, -10.0, -10.0, 20.0, 20.0, Some(SKYBLUE));
/// parent.push_child(child);
///
/// // 另一子：不测 stencil，可越界
/// let mut overflow = DrawBatch::new();
/// overflow.inherit = InheritFromParent::TRANSFORM.unclipped();
/// draw_circle(&mut overflow, 50.0, 0.0, 12.0, Some(RED));
/// parent.push_child(overflow);
/// ```
///
/// # 画笔继承时机
///
/// `color` / `sdf_feather` / `uv` 在 `push_child` 时才写入子画笔。
/// 若要在**生成顶点之前**用父色/柔边，请在 `draw_*` 前自行赋值，或先写再画：
///
/// ```
/// use vireo::prelude::*;
///
/// let mut parent = DrawBatch::new();
/// parent.set_color(ORANGE);
/// parent.sdf_feather = Some(2.0);
///
/// let mut child = DrawBatch::new();
/// child.inherit = InheritFromParent::NONE.color().sdf_feather();
/// // 需要影响本批顶点时，在 push 前同步：
/// child.set_color(parent.color);
/// child.sdf_feather = parent.sdf_feather;
/// draw_circle(&mut child, 0.0, 0.0, 20.0, None);
/// parent.push_child(child); // 再写一次画笔无妨
/// ```
///
/// # 另见
///
/// 交互示例：`cargo run --example batch_inherit`、`batch_clip`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InheritFromParent {
    /// 左乘父变换到子树（含已画顶点的 `transform_table`）。
    pub transform: bool,
    /// 覆盖子画笔 `color`（已 bake 进顶点的颜色不变）。
    pub color: bool,
    /// 覆盖子 `sdf_feather`。
    pub sdf_feather: bool,
    /// 覆盖子 `uv`。
    pub uv: bool,
    /// 父（祖先）有裁切区时：`true` = 测 stencil；`false` = 不测（可越界）。默认 `true`。
    pub clipped: bool,
}

impl Default for InheritFromParent {
    fn default() -> Self {
        Self::NONE
    }
}

impl InheritFromParent {
    /// 不继承画笔；仍默认参与父裁切（`clipped = true`）。
    ///
    /// ```
    /// use vireo::prelude::InheritFromParent;
    /// assert!(!InheritFromParent::NONE.transform);
    /// assert!(InheritFromParent::NONE.clipped);
    /// ```
    pub const NONE: Self = Self {
        transform: false,
        color: false,
        sdf_feather: false,
        uv: false,
        clipped: true,
    };
    /// 画笔全继承 + 参与裁切。
    ///
    /// ```
    /// use vireo::prelude::InheritFromParent;
    /// let i = InheritFromParent::ALL;
    /// assert!(i.transform && i.color && i.sdf_feather && i.uv && i.clipped);
    /// ```
    pub const ALL: Self = Self {
        transform: true,
        color: true,
        sdf_feather: true,
        uv: true,
        clipped: true,
    };
    /// 仅继承 transform，参与裁切。
    ///
    /// ```
    /// use vireo::prelude::InheritFromParent;
    /// let i = InheritFromParent::TRANSFORM;
    /// assert!(i.transform && !i.color && i.clipped);
    /// ```
    pub const TRANSFORM: Self = Self {
        transform: true,
        color: false,
        sdf_feather: false,
        uv: false,
        clipped: true,
    };

    /// 开启继承父 transform。
    pub const fn transform(mut self) -> Self {
        self.transform = true;
        self
    }
    /// 关闭继承父 transform。
    pub const fn no_transform(mut self) -> Self {
        self.transform = false;
        self
    }
    /// 开启继承父画笔色。
    pub const fn color(mut self) -> Self {
        self.color = true;
        self
    }
    /// 关闭继承父画笔色。
    pub const fn no_color(mut self) -> Self {
        self.color = false;
        self
    }
    /// 开启继承父 `sdf_feather`。
    pub const fn sdf_feather(mut self) -> Self {
        self.sdf_feather = true;
        self
    }
    /// 关闭继承父 `sdf_feather`。
    pub const fn no_sdf_feather(mut self) -> Self {
        self.sdf_feather = false;
        self
    }
    /// 开启继承父 `uv`。
    pub const fn uv(mut self) -> Self {
        self.uv = true;
        self
    }
    /// 关闭继承父 `uv`。
    pub const fn no_uv(mut self) -> Self {
        self.uv = false;
        self
    }
    /// 参与父 stencil 裁切（默认）。
    ///
    /// ```
    /// use vireo::prelude::InheritFromParent;
    /// assert!(InheritFromParent::NONE.unclipped().clipped().clipped);
    /// ```
    pub const fn clipped(mut self) -> Self {
        self.clipped = true;
        self
    }
    /// 不测父 stencil，可画出裁切区外。
    ///
    /// ```
    /// use vireo::prelude::InheritFromParent;
    /// let i = InheritFromParent::ALL.unclipped();
    /// assert!(!i.clipped && i.transform);
    /// ```
    pub const fn unclipped(mut self) -> Self {
        self.clipped = false;
        self
    }

    /// 是否有需在 `push_child` 写入的画笔继承（不含 `clipped`，裁切在 draw 时生效）。
    ///
    /// ```
    /// use vireo::prelude::InheritFromParent;
    /// assert!(!InheritFromParent::NONE.any());
    /// assert!(InheritFromParent::NONE.color().any());
    /// assert!(!InheritFromParent::NONE.unclipped().any()); // 仅改 clipped
    /// ```
    #[inline]
    pub fn any(self) -> bool {
        self.transform || self.color || self.sdf_feather || self.uv
    }
}

#[derive(Clone)]
pub(crate) struct TextureSegment {
    pub(crate) ndx_start: u32,
    pub(crate) ndx_count: u32,
    /// `None` = 白纹理路径（draw 时解析为 `gpu.white_bind_group`）
    pub(crate) bind_group: Option<wgpu::BindGroup>,
}

#[derive(Clone)]
pub(crate) struct InstanceTextureSegment {
    pub(crate) instance_start: u32,
    pub(crate) instance_count: u32,
    pub(crate) bind_group: Option<wgpu::BindGroup>,
}

#[derive(Clone)]
pub(crate) enum BatchShapeCommand {
    Mesh {
        ndx_start: u32,
        ndx_count: u32,
        bind_group: Option<wgpu::BindGroup>,
        texture_generation: u32,
        geometry: bool,
        material: Option<Arc<Material>>,
        blend: wgpu::BlendState,
        blend_constant: wgpu::Color,
    },
    Instances {
        instance_start: u32,
        instance_count: u32,
        bind_group: Option<wgpu::BindGroup>,
        texture_generation: u32,
        material: Option<Arc<Material>>,
        blend: wgpu::BlendState,
        blend_constant: wgpu::Color,
    },
    Particles {
        particle_start: u32,
        particle_count: u32,
        bind_group: Option<wgpu::BindGroup>,
        texture_generation: u32,
        material: Option<Arc<Material>>,
        blend: wgpu::BlendState,
        blend_constant: wgpu::Color,
    },
    GeoInstances {
        geo_instance_start: u32,
        geo_instance_count: u32,
        template_vertex_start: u32,
        template_index_start: u32,
        index_count: u32,
        bind_group: Option<wgpu::BindGroup>,
        texture_generation: u32,
        material: Option<Arc<Material>>,
        blend: wgpu::BlendState,
        blend_constant: wgpu::Color,
    },
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub(crate) enum EdgeTemplateKind {
    Polygon,
    LineChain,
}

#[derive(Clone)]
pub(crate) struct EdgeTemplate {
    pub(crate) kind: EdgeTemplateKind,
    pub(crate) point_bits: Box<[u32]>,
    pub(crate) edges: Box<[f32]>,
    pub(crate) start: u32,
}

// ------ 折线渐变：逐点色 → 弧长色带 ------
//
// 数据流：`colors: &[Color]`（公开 API，逐点） → 绝对弧长的 `(at, Color)` 列
// → Douglas–Peucker 简化（误差 ≤ `RAMP_EPS`） → 扁平 `vec4` 序列（预乘色）。
//
// 为什么内部是"弧长"而不是"逐边两端色"：色带按**实例**寻址，不需要与
// `polygon_edges` 平行的数组（退化段跳过 / 闭合 wrap 都不会错位），也不进几何模板
// 缓存（同一份几何可以换色带）。片元里由 `sdf_params.w` 取到基址。

/// 色带简化的颜色容差（8bit 输出的半个最低位）。
pub(crate) const RAMP_EPS: f32 = 1.0 / 512.0;

/// 单个色带的 stop 上限（防"4000 点 + 4000 种色"把片元里的采样循环拖成 4000 次）。
pub(crate) const RAMP_MAX_STOPS: usize = 64;

/// 折线逐点色 → 绝对弧长 stop 列 `(at, color)`。
///
/// - `at` 是**绝对**累计长度（px），片元直接与它比较，不需要总长；
/// - 退化段（`|dx| + |dy| < 0.001`）与 `intern_line_chain_edges` 用**同一判定跳过**，
///   所以 `at` 与边表里的边一一对应；
/// - 闭合链（首尾距离 < 0.001）最后一个点即首点：它的颜色被忽略，wrap 段终点用
///   `colors[0]`。
///
/// 返回值至少 2 个元素（`at = 0` 与 `at = 总长`），调用方已保证 `colors.len() ==
/// points.len()` 且 `points.len() >= 2`。
/// 折线的总弧长（与 `point_colors_to_stops` 的度量一致：退化段跳过、闭合链含 wrap 段）。
pub(crate) fn polyline_len(points: &[(f32, f32)]) -> f32 {
    let n = points.len();
    if n < 2 {
        return 0.0;
    }
    let closed = n > 2
        && (points[0].0 - points[n - 1].0).abs() < 0.001
        && (points[0].1 - points[n - 1].1).abs() < 0.001;
    let vcount = if closed { n - 1 } else { n };
    let mut acc = 0.0f32;
    for i in 0..vcount.saturating_sub(1) {
        let (ax, ay) = points[i];
        let (bx, by) = points[i + 1];
        let (dx, dy) = (bx - ax, by - ay);
        if dx.abs() + dy.abs() < 0.001 {
            continue;
        }
        acc += (dx * dx + dy * dy).sqrt();
    }
    if closed {
        let (ax, ay) = points[vcount - 1];
        let (bx, by) = points[0];
        let (dx, dy) = (bx - ax, by - ay);
        if dx.abs() + dy.abs() >= 0.001 {
            acc += (dx * dx + dy * dy).sqrt();
        }
    }
    acc
}

pub(crate) fn point_colors_to_stops(points: &[(f32, f32)], colors: &[Color]) -> Vec<(f32, Color)> {
    debug_assert_eq!(points.len(), colors.len());
    if points.len() < 2 || colors.len() != points.len() {
        return Vec::new();
    }
    let n = points.len();
    let closed = n > 2
        && (points[0].0 - points[n - 1].0).abs() < 0.001
        && (points[0].1 - points[n - 1].1).abs() < 0.001;
    let vcount = if closed { n - 1 } else { n };

    let mut stops: Vec<(f32, Color)> = Vec::with_capacity(vcount + 1);
    stops.push((0.0, colors[0]));
    let mut acc = 0.0f32;
    for i in 0..vcount.saturating_sub(1) {
        let a = points[i];
        let b = points[i + 1];
        let dx = b.0 - a.0;
        let dy = b.1 - a.1;
        if dx.abs() + dy.abs() < 0.001 {
            continue; // 退化段：与边表一致地跳过，但它后面的点仍然有颜色
        }
        acc += (dx * dx + dy * dy).sqrt();
        // 注意：`colors[i + 1]` 只在**这条段有效**时才落地。退化段（两点重合）的终点色
        // 被丢弃 —— 该处颜色本来就无法定义，几何上也没有那段边。
        stops.push((acc, colors[i + 1]));
    }
    if closed {
        // wrap 段（最后一个有效点 → 首点），终点色回到 colors[0]。
        let a = points[vcount - 1];
        let b = points[0];
        let dx = b.0 - a.0;
        let dy = b.1 - a.1;
        if dx.abs() + dy.abs() >= 0.001 {
            acc += (dx * dx + dy * dy).sqrt();
            stops.push((acc, colors[0]));
        }
    }
    if stops.len() < 2 {
        // 全退化（所有点重合）：补一个终点，保证 2 个 stop（着色器要求 count >= 1）。
        stops.push((acc.max(1e-3), colors[0]));
    }
    stops
}

/// 预乘（与片元里的混合空间一致：DP 的误差度量就是最终的视觉误差）。
#[inline]
fn premul(c: Color) -> [f32; 4] {
    [c.r * c.a, c.g * c.a, c.b * c.a, c.a]
}

/// 两个 5D 点（`at` + 预乘 rgba）在 `at` 上线性插值后的最大通道误差。
#[inline]
fn stop_error(a: (f32, [f32; 4]), b: (f32, [f32; 4]), p: (f32, [f32; 4])) -> f32 {
    let span = b.0 - a.0;
    let t = if span.abs() < 1e-6 {
        0.0
    } else {
        ((p.0 - a.0) / span).clamp(0.0, 1.0)
    };
    let mut worst = 0.0f32;
    for k in 0..4 {
        let lerp = a.1[k] + (b.1[k] - a.1[k]) * t;
        worst = worst.max((p.1[k] - lerp).abs());
    }
    worst
}

/// Douglas–Peucker 简化 `(at, premul rgba)` 折线，保留首尾与拐点，误差 ≤ `eps`。
///
/// 用显式栈而不是递归：点数上界不可信（用户可以给一条 4K 点的链）。
pub(crate) fn simplify_premul_stops(stops: &[(f32, [f32; 4])], eps: f32) -> Vec<(f32, [f32; 4])> {
    let n = stops.len();
    if n <= 2 {
        return stops.to_vec();
    }
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;
    let mut stack: Vec<(usize, usize)> = vec![(0, n - 1)];
    while let Some((lo, hi)) = stack.pop() {
        if hi <= lo + 1 {
            continue;
        }
        let mut worst = -1.0f32;
        let mut worst_i = lo;
        for i in lo + 1..hi {
            let e = stop_error(stops[lo], stops[hi], stops[i]);
            if e > worst {
                worst = e;
                worst_i = i;
            }
        }
        if worst > eps {
            keep[worst_i] = true;
            stack.push((lo, worst_i));
            stack.push((worst_i, hi));
        }
    }
    stops
        .iter()
        .enumerate()
        .filter(|(i, _)| keep[*i])
        .map(|(_, s)| *s)
        .collect()
}

/// 色带 kind：渐变坐标从哪来。
pub(crate) const RAMP_KIND_AXIAL: f32 = 0.0; // 沿角度跨满形状盒（rect/circle/polygon…）
pub(crate) const RAMP_KIND_ARC: f32 = 1.0; // 折线弧长（px）
pub(crate) const RAMP_KIND_SEGMENT: f32 = 2.0; // 单段线段参数（0..1）

/// 把 stop 列编码成扁平 `vec4` 序列（两行头 + 每 stop 2 个 vec4，颜色预乘）。
///
/// ```text
/// base + 0      : (count, kind, 0, 0)
/// base + 1      : (sinθ, cosθ, 0, 0)   —— 仅 kind 0；θ=0 ⇒ (0,1) = 自上而下
/// base + 2 + 2k : (at_k, 0, 0, 0)
/// base + 3 + 2k : 预乘 rgba_k
/// ```
pub(crate) fn encode_ramp(stops: &[(f32, [f32; 4])], kind: f32, angle_rad: f32) -> Vec<f32> {
    let mut out = Vec::with_capacity((2 + stops.len() * 2) * 4);
    out.extend_from_slice(&[stops.len() as f32, kind, 0.0, 0.0]);
    // 角度约定：0° = 自上而下（屏幕 y 向下、顺时针）⇒ 方向 = (sinθ, cosθ)。
    let (sin, cos) = angle_rad.sin_cos();
    out.extend_from_slice(&[sin, cos, 0.0, 0.0]);
    for &(at, c) in stops {
        out.extend_from_slice(&[at, 0.0, 0.0, 0.0]);
        out.extend_from_slice(&c);
    }
    out
}

/// 进程级 warn-once（避免每帧刷屏）。
static RAMP_LEN_WARNED: AtomicBool = AtomicBool::new(false);
static RAMP_GEOM_WARNED: AtomicBool = AtomicBool::new(false);

#[inline]
fn warn_once(flag: &AtomicBool, msg: &str) {
    if !flag.swap(true, Ordering::Relaxed) {
        log::warn!("{msg}");
    }
}

/// 哈希一段编码好的色带（用于去重索引）。
fn ramp_hash(ramp: &[f32]) -> u64 {
    let mut hash: u64 =
        0x517c_c1b7_2722_0a95 ^ (ramp.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for f in ramp {
        hash ^= f.to_bits() as u64;
        hash = hash.wrapping_mul(0x100_0000_01b3);
        hash ^= hash >> 32;
    }
    hash
}

/// 逐点色 → 编码好的色带（完整流水线：弧长 → 预乘 → DP 简化 → 限量 → 编码）。
///
/// `points.len()` 必须等于 `colors.len()`，否则返回空表（调用方负责降级）。
pub(crate) fn colors_to_ramp(points: &[(f32, f32)], colors: &[Color]) -> Vec<f32> {
    if points.len() < 2 || points.len() != colors.len() {
        return Vec::new();
    }
    let mut stops = point_colors_to_stops(points, colors);
    if stops.is_empty() {
        return Vec::new();
    }
    let premul_stops: Vec<(f32, [f32; 4])> =
        stops.drain(..).map(|(at, c)| (at, premul(c))).collect();
    let mut simplified = simplify_premul_stops(&premul_stops, RAMP_EPS);
    if simplified.len() > RAMP_MAX_STOPS {
        // 极端输入（每个点一种色、且怎么简化都压不下来）：均匀降采样到上限。
        // 这时误差不再有 1/255 保证 —— 由调用方 warn 一次。
        let last = premul_stops.len() - 1;
        let step = last as f32 / (RAMP_MAX_STOPS - 1) as f32;
        let picked: Vec<(f32, [f32; 4])> = (0..RAMP_MAX_STOPS)
            .map(|k| premul_stops[((k as f32 * step).round() as usize).min(last)])
            .collect();
        simplified = picked;
    }
    encode_ramp(&simplified, RAMP_KIND_ARC, 0.0)
}

/// 渐变停点 → 编码好的色带（kind 0 轴向 / 2 线段；`at` 已是 0..1 归一化坐标）。
///
/// 流水线：清垃圾 → 稳定排序 → 预乘 → DP 简化 → 限量 → 编码。
/// 返回空表 = 调用方应降级（< 2 个有效停点，或所有停点颜色相同）。
pub(crate) fn gradient_to_ramp(
    stops: &[crate::shapes::GradientStop],
    kind: f32,
    angle_deg: f32,
    arc_scale: f32,
) -> Vec<f32> {
    let mut clean: Vec<(f32, [f32; 4])> = Vec::with_capacity(stops.len());
    for s in stops {
        let c = s.color;
        if !s.at.is_finite()
            || !c.r.is_finite()
            || !c.g.is_finite()
            || !c.b.is_finite()
            || !c.a.is_finite()
        {
            continue;
        }
        // kind 1（折线弧长）把归一化 `at` 换算到 px；其余保持 0..1。
        let at = if kind == RAMP_KIND_ARC {
            s.at * arc_scale.max(0.0)
        } else {
            s.at
        };
        clean.push((at, premul(c)));
    }
    if clean.len() < 2 {
        return Vec::new();
    }
    // 稳定排序：同 `at` 保留输入顺序 ⇒ 后写的那个赢 ⇒ 形成硬边。
    clean.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    // 全等色（含 alpha）没必要求色带 —— 交给调用方按单色画，保证与老路径逐像素一致。
    let first = clean[0].1;
    if clean.iter().all(|(_, c)| *c == first) {
        return Vec::new();
    }
    let mut simplified = simplify_premul_stops(&clean, RAMP_EPS);
    if simplified.len() > RAMP_MAX_STOPS {
        let last = clean.len() - 1;
        let step = last as f32 / (RAMP_MAX_STOPS - 1) as f32;
        simplified = (0..RAMP_MAX_STOPS)
            .map(|k| clean[((k as f32 * step).round() as usize).min(last)])
            .collect();
    }
    let angle_rad = if angle_deg.is_finite() {
        angle_deg.to_radians()
    } else {
        0.0
    };
    encode_ramp(&simplified, kind, angle_rad)
}

/// 形状 → 渐变的 kind（坐标语义由形状自己决定，不由用户选）。
pub(crate) fn ramp_kind_for_shape(shape: &crate::shapes::Shape<'_>) -> f32 {
    use crate::shapes::Shape;
    match shape {
        Shape::Line { .. } => RAMP_KIND_SEGMENT,
        Shape::LineChain { .. } => RAMP_KIND_ARC,
        _ => RAMP_KIND_AXIAL,
    }
}

#[derive(Clone)]
pub struct DrawBatch {
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u32>,
    pub texts: TextEntryList,
    pub(crate) bind_group: Option<wgpu::BindGroup>,
    pub(crate) text_texture_view: Option<wgpu::TextureView>,
    pub(crate) texture_segments: Vec<TextureSegment>,
    pub(crate) instance_data: Vec<InstanceData>,
    pub(crate) instance_texture_segments: Vec<InstanceTextureSegment>,
    /// 粒子实例（`draw_particles` 推送，`ParticleInstance` 152B，VS 按 time 积分）。
    /// 与 `instances` 独立成缓冲/命令/段，默认管线零影响。
    pub(crate) particles: Vec<ParticleInstance>,
    pub(crate) particle_texture_segments: Vec<InstanceTextureSegment>,
    pub(crate) geo_instances: Vec<GeoInstance>,
    pub(crate) geo_instance_texture_segments: Vec<InstanceTextureSegment>,
    pub(crate) geo_templates: Vec<GeoTemplate>,
    pub(crate) geo_template_vertices: Vec<GeoVertex>,
    pub(crate) geo_template_indices: Vec<u32>,
    pub(crate) geo_template_map: FxHashMap<u64, u32>,
    pub(crate) shape_commands: Vec<BatchShapeCommand>,
    pub(crate) shape_texture_generation: u32,
    pub(crate) shape_mesh_end: u32,
    pub(crate) transform: Option<Transform>,
    /// 整批视图变换（**属性，非画笔状态**）。单位阵 = 无变换。
    ///
    /// 对本 batch 全部形状/文字/子树统一**左乘**（渲染期应用到 `transform_table`，
    /// 不落盘进顶点/实例）；子树继承（`flatten_events` 递归累计祖先 view）。
    ///
    /// 与 `Self::transform`（状态机，record 时逐形状烘焙）正交：`view` 是属性，
    /// flatten/draw 时整批一次消费，零 record 副作用。`Transform::IDENTITY` 是自然缺省
    /// （非 `Option`：`None` 与 `Some(IDENTITY)` 等价）。
    pub view: Transform,
    /// 本批次使用的 GPU 时间线（**属性，非画笔状态**，batch-local **不继承**子树）。
    ///
    /// - draw 阶段按此 index 读注册表时间＋绑对应 camera 组（见 `Renderer::clock_camera_group`）；
    ///   对**所有绘制生效**（形状/文字/粒子/custom VS 与 custom material），不再只影响粒子：
    ///   group 0 的相机 uniform 末尾有 `time_secs`，着色器声明
    ///   `struct Camera { projection, dpi_scale, time_secs }` 即可读。
    /// - 默认 `ClockIndex::ZERO`：用共享的默认相机组（每帧写默认钟时间，零额外绑定）。
    /// - 时钟是选择无法叠加（不像 transform 可乘），故无 `view` 式的祖先累计；
    ///   子 batch 各用各的字段，整棵子树同钟请逐个设。
    pub clock: ClockIndex,
    /// SDF 柔边宽度（逻辑像素，`None` = 几何光栅化模式，不走 SDF）。
    /// 默认值为 `Some(1.0)`；需要几何路径时显式设为 `None`。
    ///
    /// 公开 API 走 [`Self::sdf_feather`] / [`Self::set_sdf_feather`] /
    /// [`Self::clear_sdf_feather`]；字段私有，shape 内部可直接读写。
    ///
    /// 注意：SDF 图形不受 MSAA 影响。
    pub(crate) sdf_feather: Option<f32>,
    /// 当前画笔颜色；`draw_*(…, None)` 使用此值。
    /// 公开 API 走 [`Self::color`] / [`Self::set_color`]。
    pub(crate) color: crate::color::Color,
    /// 纹理坐标子区域：后续 shape 顶点 UV，以及之后 text 入队冻结的
    /// [`crate::text::TextTextureState::uv`]，均在此范围内映射。
    /// 公开 API 走 [`Self::uv`] / [`Self::set_uv`] / [`Self::clear_uv`]。
    /// 字段私有赋值不会传播到 `texts.texture_state`（潜在 bug：必须用 `set_uv`）。
    pub(crate) uv: UvRect,
    /// 多边形的边数据：每条边 4 个 f32 (nx, ny, dot(vi,n), 0)
    /// 由 draw_polygon 填充，渲染时合并到 storage buffer。
    pub polygon_edges: Vec<f32>,
    pub(crate) edge_templates: FxHashMap<u64, Vec<EdgeTemplate>>,
    /// 折线渐变的**弧长色带表**（扁平 `vec4` 序列）：`header = (count, total_arc, 0, 0)`，
    /// 之后每个 stop 占 **2 个 vec4**：`(at, 0, 0, 0)` + `(r, g, b, a)`（**预乘**）。
    ///
    /// 与 [`Self::polygon_edges`] 刻意**不平行**：色带按**实例**寻址（下标存在
    /// `sdf_params.w`），不参与几何模板缓存（`edge_templates`）——
    /// 同一份几何可以随时换色带，不存在"边对色错"的失效面。
    ///
    /// 由 [`Self::instance_line_chain_colors`] 填充；单色折线不产生任何条目。
    pub(crate) ramps: Vec<f32>,
    /// 色带去重索引：内容哈希 → 候选基址（vec4 单位）。命中仍要逐项校验（防哈希碰撞）。
    pub(crate) ramp_map: FxHashMap<u64, Vec<u32>>,
    /// 变换矩阵表（batch 内去重）。每个矩阵 12 f32（mat3x3，列 vec4-padded）。
    ///
    /// **槽 0 固定为单位矩阵**（`new`/`clear` 时写入，形状从 1 起占用）：
    /// - `transform_index == 0` = 恒等（与全局 `Renderer` 表槽 0、`draw_text` 默认 0 一致）
    /// - 切勿把第一个形状的平移写进槽 0，否则 `draw_text` 会二次平移（右下偏）
    /// - `push_child` 左乘父矩阵时会改写整表（含槽 0）；继承后槽 0 = 父变换，语义仍正确
    pub(crate) transform_table: Vec<f32>,
    /// hash → local index 映射（batch 内去重）。恒等矩阵始终映射到 0。
    pub(crate) transform_map: FxHashMap<u64, u32>,
    /// 是否含 SDF 顶点（避免 draw 时全表扫描）。
    pub(crate) has_sdf: bool,
    /// 当前 transform 的已注册 index 缓存；transform 变更时失效。
    pub(crate) cached_transform_index: Option<u32>,
    /// 子 batch（绘制顺序：本 batch 的 shapes → texts → 各 child 递归）。
    pub children: Vec<DrawBatch>,
    /// 本 batch 的几何作为**子 batch** 的裁切区，默认 `false`（仅顺序层叠）。
    ///
    /// 作用域（易错点）：
    /// - **只裁子 batch，不裁自身** —— 自身几何就是 mask 的来源（stencil 写掩码）。
    /// - 自身也要被裁：用 `area_include`（Area 裁自身）或 [`Self::clip_self`]（矩形窗口）。
    /// - 自身无几何且无 `scissor` 时裁剪不会生效（dev 构建 `debug_assert` 提示）。
    ///
    /// 路径选择：几何为单个轴对齐矩形时用 scissor（`auto_scissor`），否则 stencil。
    pub clips_children: bool,
    /// 本 batch 自身内容是否也受本 batch 的**矩形 scissor 窗口**裁剪，默认 `false`。
    ///
    /// - 仅 scissor 路径有效：显式 [`Self::scissor`]，或 `clips_children` 触发的
    ///   auto-scissor（几何本身是单个轴对齐矩形）。
    /// - stencil 路径（`clips_children` + 非矩形几何）中自身几何就是 mask，不存在
    ///   "再裁一次"；mask 之外的内容应放进子 batch。
    /// - Area 路径本来就裁自身（见 [`Self::area_include`]），与 stencil 正交。
    pub clip_self: bool,
    /// 被 `push_child` 挂到父下时，从父写入本节点（及 transform 时整棵子树）的属性。
    pub inherit: InheritFromParent,
    /// 本 batch 可见区 include（`None` = Full）。与 `area_exclude` 合成有效 Area。
    /// 与 `clips_children` 正交：可见 = 祖先 stencil ∧ 有效 Area。
    pub area_include: Option<Area>,
    /// 本 batch 可见区 exclude（`None` = Empty）。
    pub area_exclude: Option<Area>,
    /// 本 batch 子树 AABB 模式：
    /// - `None`：不裁剪（始终绘制）
    /// - `Some(None)`：自动计算当前 batch 及其子树的世界坐标 AABB，会应用 transform
    /// - `Some(Some(rect))`：手动指定最终的世界坐标轴对齐 AABB；不会再应用 batch
    ///   或父节点 transform，transform 改变后需由调用者同步更新
    pub bounds: Option<Option<Rect>>,
    /// 矩形裁剪窗口（逻辑世界坐标，必须轴对齐）。
    ///
    /// - **矩形裁剪优先用本字段**；非矩形或需要布尔组合时用 `area_include` + stencil。
    /// - 默认**只裁子 batch**；自身内容要一起裁请设 [`Self::clip_self`] = `true`。
    /// - 独立于 `clips_children`：设了本字段就走 scissor 路径（即使 `clips_children=false`）。
    /// - 与 Area 互斥：`area_include`/`area_exclude` 生效时走 stencil，本字段被忽略。
    /// - `None` = 不走矩形窗口（`clips_children` 且几何恰为单矩形时会自动探测）。
    pub scissor: Option<Rect>,
    /// 文本裁剪默认值（**逻辑像素、batch 局部坐标**）。超出区域的字元被 CPU 裁切
    /// （glyphon per-glyph clip）；`None` = 不裁。可被 `TextOverride.clip` 单条覆盖。
    ///
    /// - 坐标空间：先 × DPI 转物理、再随 batch `transform` / `view` 变换 —— 传的是
    ///   变换**前**的局部坐标（带 `set_position`/`set_scale` 时不要传屏幕坐标）。
    /// - **不被 `push_child` 继承**（`InheritFromParent` 只覆盖 color / sdf_feather /
    ///   uv / transform）；子 batch 需要就各自设置。
    /// - 与 `scissor` / Area 无关：那是 GPU 裁剪，本字段是逐字形 CPU 裁切。
    pub text_clip: Option<crate::glyphon::TextBounds>,
    /// 自定义材质（**画笔状态机**，同 `color`/`transform`/`sdf_feather`）。
    ///
    /// - `Some(mat)` = 后续 shape 走该材质的 fragment shader；
    ///   shape 仍按绘制路径走对应顶点管线（`sdf_feather = Some` → SDF 实例，
    ///   `None` → 几何实例）；带 custom VS 时须匹配该路径的输入契约，
    ///   不支持则跳过该形状（`warn_unsupported_once`，不回落 mesh）；
    ///   text 仍走 glyphon 顶点管线。
    /// - `None` = 内置管线（默认）。
    /// - 与 `clips_children` / Area stencil 兼容（自有 stencil pipeline 缓存）。
    ///
    /// 每个 shape 在 record 时捕获当前材质，render 时按 shape 自带的材质选 pipeline。
    /// 批内可自由切换（`Some(A) → None → Some(B)`），不同材质的 shape 不会合并 draw call。
    ///
    /// 公开 API 走 [`Self::custom_material`] / [`Self::set_custom_material`] /
    /// [`Self::clear_custom_material`]；字段私有，shape 内部可直接读。
    pub(crate) custom_material: Option<Arc<Material>>,
    /// 混合状态机（同 `color`/`custom_material`，形状＋文字共用）。
    /// 默认 `ALPHA_BLENDING`。record 时逐 shape/text 冻结，批内可自由切换；
    /// 不同 blend 不合并 draw call（`preserve_order=false` 重排时按 blend 分组）。
    ///
    /// 语义 = wgpu 原样（color/alpha 各一道 `src_factor×src OP dst_factor×dst`），用户自负：
    /// `Constant` 系数读默认黑常数，除非配 [`Self::blend_constant`]；
    /// `Src1` 系要 dual-source feature（vireo 不开，硬传报 validation 错）；
    /// Screen 类是近似（真 Photoshop Screen 要乘积项，单方程表达不了）。
    ///
    /// 公开 API 走 [`Self::blend_state`] / [`Self::set_blend_state`] /
    /// [`Self::clear_blend_state`]；字段私有，shape 内部可直接读。
    pub(crate) blend_state: wgpu::BlendState,
    /// blend 常量（`Constant`/`OneMinusConstant` 系数用；默认透明黑 = wgpu 默认行为）。
    /// 同 blend 一起逐 shape/text 冻结。注意类型是 `wgpu::Color`（f64），
    /// 不是 prelude 的 `Color`（f32 画笔色）——同名不同类型。
    ///
    /// 公开 API 走 [`Self::blend_constant`] / [`Self::set_blend_constant`]。
    pub(crate) blend_constant: wgpu::Color,
    /// Dynamic uniform/storage offsets for group 3 binding（逐 draw 偏移，字节）。
    /// 长度必须等于 BGL 中 `has_dynamic_offset` 的 binding 数量。
    pub dynamic_offsets: Vec<u32>,
    /// 是否保留 shape 调用顺序。
    /// - `true`（默认）：按 `draw_*` 调用顺序绘制（保持 z 序）。
    /// - `false`：允许 renderer 按（mesh/instance 种类、geometry 模式、bind group）
    ///   重排并合并本 batch 的绘制命令，减少 pipeline 切换 / draw call。
    ///   代价：混合 SDF/几何或不同贴图时绘制顺序不保证，可能改变视觉层叠。
    pub preserve_order: bool,
    /// 是否把本 batch 的 geo 实例按模板分组（`sdf_feather=None` 的几何路径）。
    /// - `true`：draw 阶段把同模板的 geo 实例重排到连续范围并合并，整个 batch
    ///   同模板实例只占 1 个 draw call（draw call 数 = 模板种类数）。
    ///   代价：geo 实例间的相对顺序（z 序）不再保留，相同模板的实例一起绘制。
    /// - `false`（默认）：保持 `draw_*` 调用顺序，仅相邻且范围连续的实例合并。
    ///
    /// 与 [`Self::preserve_order`] 独立：此属性只作用于 geo 实例路径；
    /// `preserve_order` 控制的是重排后的段是否按 sort_key 再排序合并。
    pub merge_geo_templates: bool,
    /// 是否把本 batch 的 SDF 实例按绘制状态重排到连续范围（默认 `false`）。
    ///
    /// - `true`：draw 阶段按 `(bind group, material, blend, blend constant)` 重排
    ///   实例数据，使同状态实例物理连续，从而可合并 draw call（交替 blend / 材质的
    ///   场景可从「每段一 dc」降到「状态种类数」个 dc）。
    /// - 仅在 `preserve_order = false` 且 `shape_commands` 有效时生效；代价是
    ///   同 batch 内的层叠顺序不再保留（与 `preserve_order = false` 的语义一致）。
    /// - geo 实例请用 [`Self::merge_geo_templates`]（按模板分组）。
    pub merge_instance_states: bool,
}

impl Default for DrawBatch {
    fn default() -> Self {
        Self::new()
    }
}

impl DrawBatch {
    /// 新建录制批。内部约 20 个小 `Vec` 各做一次堆分配，且容量种子较小
    /// （如 `particles` 从 32 起），首帧大负载会经历几何级 regrow＋memcpy。
    /// 帧循环里复用更划算：循环外 `new()` 一次，帧内用 [`DrawBatch::clear`]
    /// （只归零长度、保留容量），能省掉每帧的分配与 regrow 开销。
    pub fn new() -> Self {
        let mut transform_table = Vec::with_capacity(48);
        let mut transform_map = FxHashMap::default();
        seed_identity_transform_table(&mut transform_table, &mut transform_map);
        Self {
            vertices: Vec::with_capacity(64),
            indices: Vec::with_capacity(96),
            texts: TextEntryList::new(),
            bind_group: None,
            text_texture_view: None,
            texture_segments: Vec::with_capacity(2),
            instance_data: Vec::with_capacity(32),
            instance_texture_segments: Vec::with_capacity(2),
            particles: Vec::with_capacity(32),
            particle_texture_segments: Vec::with_capacity(2),
            geo_instances: Vec::with_capacity(32),
            geo_instance_texture_segments: Vec::with_capacity(2),
            geo_templates: Vec::with_capacity(8),
            geo_template_vertices: Vec::with_capacity(64),
            geo_template_indices: Vec::with_capacity(96),
            geo_template_map: FxHashMap::default(),
            shape_commands: Vec::with_capacity(8),
            shape_texture_generation: 0,
            shape_mesh_end: 0,
            transform: None,
            view: Transform::IDENTITY,
            clock: ClockIndex::ZERO,
            sdf_feather: Some(1.0),
            color: crate::color::colors::WHITE,
            uv: UvRect::default(),
            polygon_edges: Vec::with_capacity(16),
            edge_templates: FxHashMap::default(),
            ramps: Vec::new(),
            ramp_map: FxHashMap::default(),
            transform_table,
            transform_map,
            has_sdf: false,
            cached_transform_index: None,
            children: Vec::new(),
            clips_children: false,
            clip_self: false,
            inherit: InheritFromParent::NONE,
            area_include: None,
            area_exclude: None,
            bounds: Some(None),
            scissor: None,
            text_clip: None,
            custom_material: None,
            blend_state: wgpu::BlendState::ALPHA_BLENDING,
            blend_constant: wgpu::Color::TRANSPARENT,
            dynamic_offsets: Vec::new(),
            preserve_order: true,
            merge_geo_templates: false,
            merge_instance_states: false,
        }
    }

    /// 将本批次的形状命令编码到已有的 `RenderPass` 中（由渲染器合并阶段计算好偏移
    /// 与管线状态，此处只负责发 GPU 绘制命令）。
    ///
    /// 这是 `Renderer::draw` 的单 pass 路径内部使用；对外暴露后，用户可自行组织
    /// Pass 结构（深度预通道＋着色通道、场景／后处理／UI 同一 Pass 内分段），把多个
    /// batch 编码进同一个 Pass，无需额外全屏采样合成回主屏。
    ///
    /// 返回本批次发出的 `draw_indexed` 调用次数。
    #[allow(unused_assignments)]
    pub(crate) fn encode_into(
        mut pass: &mut wgpu::RenderPass,
        info: &BatchEncodeInfo,
        ctx: &BatchEncodeCtx,
    ) -> u32 {
        let mut shape_draw_calls: u32 = 0;
        let mut shapes_bound = false;
        let mut last_geometry: Option<bool> = None;
        let mut last_stencil_op: u32 = u32::MAX;
        let mut last_custom_ptr: *const Material = std::ptr::null();
        let mut last_blend: Option<wgpu::BlendState> = None;
        let mut last_dynamic_offsets: Vec<u32> = Vec::new();

        let engine_bg = ctx.engine_bg;
        // group 0 的相机组：默认钟用共享组（`time_secs` 每帧写默认时间），
        // 非默认钟才现取该时钟自己的 80B camera buffer（每个 batch 最多一次）。
        let clock_bg = (info.clock != crate::gpu::ClockIndex::ZERO)
            .then(|| ctx.renderer.clock_camera_group(info.clock));
        let camera_bg = clock_bg.as_ref().unwrap_or(ctx.camera_bind_group);
        let mut material_blends: Vec<Option<wgpu::BlendState>> = Vec::new();

        if !info.ordered.is_empty() {
            for segment in info.ordered {
                match segment {
                    OrderedShapeSegment::Mesh {
                        ndx_start,
                        ndx_count,
                        bind_group,
                        geometry,
                        material,
                        blend,
                        blend_constant,
                    } => {
                        // P3: resolve user bind groups for self-managed materials.
                        let user_bind_groups = material
                            .as_ref()
                            .map(|m| m.ensure_bind_groups(&ctx.gpu.device, &ctx.gpu.queue))
                            .unwrap_or_default();
                        let is_self_managed = !user_bind_groups.is_empty();
                        // Regular materials resolve seg_custom_bg for group 3 binding.
                        let seg_custom_bg: Option<wgpu::BindGroup> = if !is_self_managed {
                            material
                                .as_ref()
                                .and_then(|m| m.ensure_bind_group(&ctx.gpu.device, &ctx.gpu.queue))
                        } else {
                            None
                        };
                        if material.is_some()
                            && !is_self_managed
                            && material.as_ref().is_some_and(|m| m.bgl().is_some())
                            && seg_custom_bg.is_none()
                        {
                            continue;
                        }
                        let seg_ptr: *const Material =
                            material.as_ref().map_or(std::ptr::null(), Arc::as_ptr);
                        let seg_use_custom = material.is_some();

                        let need_rebind = !shapes_bound
                            || seg_ptr != last_custom_ptr
                            || (!seg_use_custom && last_geometry != Some(*geometry))
                            || (!seg_use_custom && last_blend != Some(*blend))
                            || (info.uses_stencil && info.pipe_op != last_stencil_op)
                            || info.dynamic_offsets != last_dynamic_offsets.as_slice();
                        if need_rebind {
                            let tmp_pipe: wgpu::RenderPipeline;
                            let custom_pipe: Option<Arc<wgpu::RenderPipeline>> = if seg_use_custom {
                                let mat = material.as_ref().unwrap();
                                match ctx.gpu.ensure_material_pipeline(
                                    mat,
                                    MaterialTarget::Shape,
                                    ctx.sample_count,
                                    ctx.alpha_to_coverage,
                                    ctx.per_sample,
                                    info.has_ds,
                                    info.uses_stencil,
                                    if info.uses_stencil {
                                        info.pipe_op.min(4)
                                    } else {
                                        0
                                    },
                                    crate::gpu::ShapeVertexLayout::Mesh,
                                    Self::material_blends(
                                        &mut material_blends,
                                        *blend,
                                        info.target_blends,
                                    ),
                                ) {
                                    Ok(p) => Some(p),
                                    Err(err) => {
                                        log::warn!(
                                            "custom material pipeline unavailable (mesh layout): {err}"
                                        );
                                        None
                                    }
                                }
                            } else {
                                None
                            };
                            let _use_custom_pipe = custom_pipe.is_some();

                            let pipe: &wgpu::RenderPipeline = if let Some(p) = custom_pipe.as_ref()
                            {
                                p
                            } else if info.uses_stencil {
                                tmp_pipe = ctx.gpu.ensure_stencil_pipeline(
                                    ctx.sample_count,
                                    ctx.alpha_to_coverage,
                                    ctx.per_sample,
                                    *geometry,
                                    info.pipe_op.min(4),
                                    *blend,
                                    info.target_blends.len().max(1) as u32,
                                );
                                &tmp_pipe
                            } else {
                                tmp_pipe = ctx.gpu.ensure_pipeline(
                                    ctx.sample_count,
                                    ctx.alpha_to_coverage,
                                    ctx.per_sample,
                                    info.has_ds,
                                    *geometry,
                                    *blend,
                                    info.target_blends.len().max(1) as u32,
                                );
                                &tmp_pipe
                            };
                            pass.set_pipeline(pipe);
                            if !is_self_managed {
                                pass.set_bind_group(0, camera_bg, &[]);
                                pass.set_bind_group(2, engine_bg, &[]);
                            }
                            for (group_index, bg) in &user_bind_groups {
                                pass.set_bind_group(*group_index, bg, &[]);
                            }
                            if !is_self_managed {
                                if let Some(bg) = seg_custom_bg.as_ref() {
                                    pass.set_bind_group(3, bg, &info.dynamic_offsets);
                                }
                            }
                            pass.set_vertex_buffer(
                                0,
                                ctx.vertex_buf.expect("vertex buffer").slice(..),
                            );
                            pass.set_index_buffer(
                                ctx.index_buf.expect("index buffer").slice(..),
                                wgpu::IndexFormat::Uint32,
                            );
                            shapes_bound = true;
                            last_custom_ptr = seg_ptr;
                            last_geometry = Some(*geometry);
                            last_blend = Some(*blend);
                            last_stencil_op = info.pipe_op;
                            last_dynamic_offsets.copy_from_slice(info.dynamic_offsets);
                        }
                        if info.uses_stencil {
                            pass.set_stencil_reference(info.stencil_ref);
                        }
                        Self::sync_blend_constant(pass, *blend, *blend_constant);
                        if !is_self_managed {
                            pass.set_bind_group(1, bind_group, &[]);
                        }
                        pass.draw_indexed(
                            *ndx_start..*ndx_start + *ndx_count,
                            info.base_vertex,
                            0..1,
                        );
                        shape_draw_calls += 1;
                    }
                    OrderedShapeSegment::Instances(segment) => {
                        let seg_material = &segment.material;
                        // P3: resolve user bind groups for self-managed materials.
                        let user_bind_groups = seg_material
                            .as_ref()
                            .map(|m| m.ensure_bind_groups(&ctx.gpu.device, &ctx.gpu.queue))
                            .unwrap_or_default();
                        let is_self_managed = !user_bind_groups.is_empty();
                        let seg_custom_bg: Option<wgpu::BindGroup> = if !is_self_managed {
                            seg_material
                                .as_ref()
                                .and_then(|m| m.ensure_bind_group(&ctx.gpu.device, &ctx.gpu.queue))
                        } else {
                            None
                        };
                        if seg_material.is_some()
                            && !is_self_managed
                            && seg_material.as_ref().is_some_and(|m| m.bgl().is_some())
                            && seg_custom_bg.is_none()
                        {
                            shapes_bound = false;
                            last_geometry = None;
                            continue;
                        }
                        let seg_use_custom = seg_material.is_some();
                        let custom_pipe: Option<Arc<wgpu::RenderPipeline>> = if seg_use_custom {
                            let mat = seg_material.as_ref().unwrap();
                            match ctx.gpu.ensure_material_pipeline(
                                mat,
                                MaterialTarget::Shape,
                                ctx.sample_count,
                                ctx.alpha_to_coverage,
                                ctx.per_sample,
                                info.has_ds,
                                info.uses_stencil,
                                if info.uses_stencil {
                                    info.pipe_op.min(4)
                                } else {
                                    0
                                },
                                crate::gpu::ShapeVertexLayout::SdfInstance,
                                Self::material_blends(
                                    &mut material_blends,
                                    segment.blend,
                                    info.target_blends,
                                ),
                            ) {
                                Ok(p) => Some(p),
                                Err(err) => {
                                    log::warn!(
                                        "custom material pipeline unavailable (SDF instance layout): {err}"
                                    );
                                    None
                                }
                            }
                        } else {
                            None
                        };

                        if let Some(custom_pipe) = custom_pipe.as_ref() {
                            pass.set_pipeline(custom_pipe);
                            if !is_self_managed {
                                pass.set_bind_group(0, camera_bg, &[]);
                                pass.set_bind_group(1, &segment.bind_group, &[]);
                                pass.set_bind_group(2, engine_bg, &[]);
                            }
                            for (group_index, bg) in &user_bind_groups {
                                pass.set_bind_group(*group_index, bg, &[]);
                            }
                            if !is_self_managed {
                                if let Some(bg) = seg_custom_bg.as_ref() {
                                    pass.set_bind_group(3, bg, &info.dynamic_offsets);
                                }
                            }
                            pass.set_vertex_buffer(0, ctx.gpu.instance_quad_vertex_buf.slice(..));
                            pass.set_index_buffer(
                                ctx.gpu.instance_quad_index_buf.slice(..),
                                wgpu::IndexFormat::Uint32,
                            );
                            if info.uses_stencil {
                                pass.set_stencil_reference(info.stencil_ref);
                            }
                            Self::sync_blend_constant(
                                &mut pass,
                                segment.blend,
                                segment.blend_constant,
                            );
                            pass.draw_indexed(
                                0..6,
                                0,
                                segment.instance_start
                                    ..segment.instance_start + segment.instance_count,
                            );
                            shape_draw_calls += 1;
                        } else {
                            let instance_pipeline = ctx.gpu.ensure_instance_pipeline(
                                ctx.sample_count,
                                ctx.alpha_to_coverage,
                                ctx.per_sample,
                                info.has_ds,
                                info.uses_stencil,
                                info.pipe_op,
                                segment.blend,
                                info.target_blends.len().max(1) as u32,
                            );
                            pass.set_pipeline(&instance_pipeline);
                            if !is_self_managed {
                                pass.set_bind_group(0, camera_bg, &[]);
                                pass.set_bind_group(1, &segment.bind_group, &[]);
                                pass.set_bind_group(2, engine_bg, &[]);
                            }
                            for (group_index, bg) in &user_bind_groups {
                                pass.set_bind_group(*group_index, bg, &[]);
                            }
                            pass.set_vertex_buffer(0, ctx.gpu.instance_quad_vertex_buf.slice(..));
                            pass.set_index_buffer(
                                ctx.gpu.instance_quad_index_buf.slice(..),
                                wgpu::IndexFormat::Uint32,
                            );
                            if info.uses_stencil {
                                pass.set_stencil_reference(info.stencil_ref);
                            }
                            Self::sync_blend_constant(
                                &mut pass,
                                segment.blend,
                                segment.blend_constant,
                            );
                            pass.draw_indexed(
                                0..6,
                                0,
                                segment.instance_start
                                    ..segment.instance_start + segment.instance_count,
                            );
                            shape_draw_calls += 1;
                        }
                        shapes_bound = false;
                        last_geometry = None;
                    }
                    OrderedShapeSegment::Particles(segment) => {
                        let seg_material = &segment.material;
                        // P3: resolve user bind groups for self-managed materials.
                        let user_bind_groups = seg_material
                            .as_ref()
                            .map(|m| m.ensure_bind_groups(&ctx.gpu.device, &ctx.gpu.queue))
                            .unwrap_or_default();
                        let is_self_managed = !user_bind_groups.is_empty();
                        let seg_custom_bg: Option<wgpu::BindGroup> = if !is_self_managed {
                            seg_material
                                .as_ref()
                                .and_then(|m| m.ensure_bind_group(&ctx.gpu.device, &ctx.gpu.queue))
                        } else {
                            None
                        };
                        if seg_material.is_some()
                            && !is_self_managed
                            && seg_material.as_ref().is_some_and(|m| m.bgl().is_some())
                            && seg_custom_bg.is_none()
                        {
                            shapes_bound = false;
                            last_geometry = None;
                            continue;
                        }
                        let seg_use_custom = seg_material.is_some();
                        let has_custom_vs = seg_material
                            .as_ref()
                            .map(|m| m.has_custom_vertex_shader())
                            .unwrap_or(false);
                        let custom_pipe: Option<Arc<wgpu::RenderPipeline>> = if seg_use_custom
                            && !has_custom_vs
                        {
                            let mat = seg_material.as_ref().unwrap();
                            match ctx.gpu.ensure_material_pipeline(
                                mat,
                                MaterialTarget::Shape,
                                ctx.sample_count,
                                ctx.alpha_to_coverage,
                                ctx.per_sample,
                                info.has_ds,
                                info.uses_stencil,
                                if info.uses_stencil {
                                    info.pipe_op.min(4)
                                } else {
                                    0
                                },
                                crate::gpu::ShapeVertexLayout::Particle,
                                Self::material_blends(
                                    &mut material_blends,
                                    segment.blend,
                                    info.target_blends,
                                ),
                            ) {
                                Ok(p) => Some(p),
                                Err(err) => {
                                    log::warn!(
                                        "custom material pipeline unavailable (particle layout): {err}"
                                    );
                                    None
                                }
                            }
                        } else {
                            None
                        };

                        if let Some(custom_pipe) = custom_pipe.as_ref() {
                            pass.set_pipeline(custom_pipe);
                            if !is_self_managed {
                                pass.set_bind_group(0, camera_bg, &[]);
                                pass.set_bind_group(1, &segment.bind_group, &[]);
                                pass.set_bind_group(2, engine_bg, &[]);
                            }
                            for (group_index, bg) in &user_bind_groups {
                                pass.set_bind_group(*group_index, bg, &[]);
                            }
                            if let Some(bg) = seg_custom_bg.as_ref() {
                                pass.set_bind_group(3, bg, &info.dynamic_offsets);
                            }
                            pass.set_vertex_buffer(0, ctx.gpu.instance_quad_vertex_buf.slice(..));
                            pass.set_vertex_buffer(
                                1,
                                ctx.particle_buf.expect("particle buffer").slice(..),
                            );
                            pass.set_index_buffer(
                                ctx.gpu.instance_quad_index_buf.slice(..),
                                wgpu::IndexFormat::Uint32,
                            );
                            if info.uses_stencil {
                                pass.set_stencil_reference(info.stencil_ref);
                            }
                            Self::sync_blend_constant(
                                &mut pass,
                                segment.blend,
                                segment.blend_constant,
                            );
                            pass.draw_indexed(
                                0..6,
                                0,
                                segment.particle_start
                                    ..segment.particle_start + segment.particle_count,
                            );
                            shape_draw_calls += 1;
                        } else {
                            let particle_pipeline = ctx.gpu.ensure_particle_pipeline(
                                ctx.sample_count,
                                ctx.alpha_to_coverage,
                                ctx.per_sample,
                                info.has_ds,
                                info.uses_stencil,
                                info.pipe_op,
                                segment.blend,
                                info.target_blends.len().max(1) as u32,
                            );
                            pass.set_pipeline(&particle_pipeline);
                            if !is_self_managed {
                                pass.set_bind_group(0, camera_bg, &[]);
                                pass.set_bind_group(1, &segment.bind_group, &[]);
                                pass.set_bind_group(2, engine_bg, &[]);
                            }
                            for (group_index, bg) in &user_bind_groups {
                                pass.set_bind_group(*group_index, bg, &[]);
                            }
                            pass.set_vertex_buffer(0, ctx.gpu.instance_quad_vertex_buf.slice(..));
                            pass.set_vertex_buffer(
                                1,
                                ctx.particle_buf.expect("particle buffer").slice(..),
                            );
                            pass.set_index_buffer(
                                ctx.gpu.instance_quad_index_buf.slice(..),
                                wgpu::IndexFormat::Uint32,
                            );
                            if info.uses_stencil {
                                pass.set_stencil_reference(info.stencil_ref);
                            }
                            Self::sync_blend_constant(
                                &mut pass,
                                segment.blend,
                                segment.blend_constant,
                            );
                            pass.draw_indexed(
                                0..6,
                                0,
                                segment.particle_start
                                    ..segment.particle_start + segment.particle_count,
                            );
                            shape_draw_calls += 1;
                        }
                        shapes_bound = false;
                        last_geometry = None;
                    }
                    OrderedShapeSegment::GeoInstances(segment) => {
                        let seg_material = &segment.material;
                        // P3: resolve user bind groups for self-managed materials.
                        let user_bind_groups = seg_material
                            .as_ref()
                            .map(|m| m.ensure_bind_groups(&ctx.gpu.device, &ctx.gpu.queue))
                            .unwrap_or_default();
                        let is_self_managed = !user_bind_groups.is_empty();
                        let seg_custom_bg: Option<wgpu::BindGroup> = if !is_self_managed {
                            seg_material
                                .as_ref()
                                .and_then(|m| m.ensure_bind_group(&ctx.gpu.device, &ctx.gpu.queue))
                        } else {
                            None
                        };
                        if seg_material.is_some()
                            && !is_self_managed
                            && seg_material.as_ref().is_some_and(|m| m.bgl().is_some())
                            && seg_custom_bg.is_none()
                        {
                            shapes_bound = false;
                            last_geometry = None;
                            continue;
                        }
                        let seg_use_custom = seg_material.is_some();
                        let custom_pipe: Option<Arc<wgpu::RenderPipeline>> = if seg_use_custom {
                            let mat = seg_material.as_ref().unwrap();
                            match ctx.gpu.ensure_material_pipeline(
                                mat,
                                MaterialTarget::Shape,
                                ctx.sample_count,
                                ctx.alpha_to_coverage,
                                ctx.per_sample,
                                info.has_ds,
                                info.uses_stencil,
                                if info.uses_stencil {
                                    info.pipe_op.min(4)
                                } else {
                                    0
                                },
                                crate::gpu::ShapeVertexLayout::GeoInstance,
                                Self::material_blends(
                                    &mut material_blends,
                                    segment.blend,
                                    info.target_blends,
                                ),
                            ) {
                                Ok(p) => Some(p),
                                Err(err) => {
                                    log::warn!(
                                        "custom material pipeline unavailable (geo instance layout): {err}"
                                    );
                                    None
                                }
                            }
                        } else {
                            None
                        };

                        if let Some(custom_pipe) = custom_pipe.as_ref() {
                            pass.set_pipeline(custom_pipe);
                            if !is_self_managed {
                                pass.set_bind_group(0, camera_bg, &[]);
                                pass.set_bind_group(1, &segment.bind_group, &[]);
                                pass.set_bind_group(2, engine_bg, &[]);
                            }
                            for (group_index, bg) in &user_bind_groups {
                                pass.set_bind_group(*group_index, bg, &[]);
                            }
                            if let Some(bg) = seg_custom_bg.as_ref() {
                                pass.set_bind_group(3, bg, &info.dynamic_offsets);
                            }
                            pass.set_vertex_buffer(
                                0,
                                ctx.geo_template_vbuf
                                    .expect("geo template vertex buffer")
                                    .slice(..),
                            );
                            pass.set_vertex_buffer(
                                1,
                                ctx.geo_instance_buf.expect("geo instance buffer").slice(..),
                            );
                            pass.set_index_buffer(
                                ctx.geo_template_ibuf
                                    .expect("geo template index buffer")
                                    .slice(..),
                                wgpu::IndexFormat::Uint32,
                            );
                            if info.uses_stencil {
                                pass.set_stencil_reference(info.stencil_ref);
                            }
                            Self::sync_blend_constant(
                                &mut pass,
                                segment.blend,
                                segment.blend_constant,
                            );
                            pass.draw_indexed(
                                segment.template_index_start
                                    ..segment.template_index_start + segment.index_count,
                                segment.template_vertex_start as i32,
                                segment.geo_instance_start
                                    ..segment.geo_instance_start + segment.geo_instance_count,
                            );
                            shape_draw_calls += 1;
                        } else {
                            let geo_pipeline = ctx.gpu.ensure_geo_instance_pipeline(
                                ctx.sample_count,
                                ctx.alpha_to_coverage,
                                ctx.per_sample,
                                info.has_ds,
                                info.uses_stencil,
                                info.pipe_op,
                                segment.blend,
                                info.target_blends.len().max(1) as u32,
                            );
                            pass.set_pipeline(&geo_pipeline);
                            if !is_self_managed {
                                pass.set_bind_group(0, camera_bg, &[]);
                                pass.set_bind_group(1, &segment.bind_group, &[]);
                                pass.set_bind_group(2, engine_bg, &[]);
                            }
                            for (group_index, bg) in &user_bind_groups {
                                pass.set_bind_group(*group_index, bg, &[]);
                            }
                            pass.set_vertex_buffer(
                                0,
                                ctx.geo_template_vbuf
                                    .expect("geo template vertex buffer")
                                    .slice(..),
                            );
                            pass.set_vertex_buffer(
                                1,
                                ctx.geo_instance_buf.expect("geo instance buffer").slice(..),
                            );
                            pass.set_index_buffer(
                                ctx.geo_template_ibuf
                                    .expect("geo template index buffer")
                                    .slice(..),
                                wgpu::IndexFormat::Uint32,
                            );
                            if info.uses_stencil {
                                pass.set_stencil_reference(info.stencil_ref);
                            }
                            Self::sync_blend_constant(
                                &mut pass,
                                segment.blend,
                                segment.blend_constant,
                            );
                            pass.draw_indexed(
                                segment.template_index_start
                                    ..segment.template_index_start + segment.index_count,
                                segment.template_vertex_start as i32,
                                segment.geo_instance_start
                                    ..segment.geo_instance_start + segment.geo_instance_count,
                            );
                            shape_draw_calls += 1;
                        }
                        shapes_bound = false;
                        last_geometry = None;
                    }
                }
            }
        } else {
            let custom_ptr: *const Material = info
                .custom_material
                .as_ref()
                .map_or(std::ptr::null(), Arc::as_ptr);
            let use_custom = info.custom_material.is_some();
            let has_custom_vs = info
                .custom_material
                .as_ref()
                .map(|m| m.has_custom_vertex_shader())
                .unwrap_or(false);
            let use_custom_particles = use_custom && !has_custom_vs;
            // P3: resolve user bind groups for self-managed materials.
            let user_bind_groups = info
                .custom_material
                .as_ref()
                .map(|m| m.ensure_bind_groups(&ctx.gpu.device, &ctx.gpu.queue))
                .unwrap_or_default();
            let is_self_managed = !user_bind_groups.is_empty();
            let custom_bg: Option<wgpu::BindGroup> = if !is_self_managed {
                info.custom_material
                    .as_ref()
                    .and_then(|m| m.ensure_bind_group(&ctx.gpu.device, &ctx.gpu.queue))
            } else {
                None
            };
            if info.custom_material.is_some()
                && !is_self_managed
                && info
                    .custom_material
                    .as_ref()
                    .is_some_and(|m| m.bgl().is_some())
                && custom_bg.is_none()
            {
                // skip whole batch
            } else {
                let need_rebind = !shapes_bound
                    || custom_ptr != last_custom_ptr
                    || (!use_custom && last_geometry != Some(info.geometry))
                    || (!use_custom && last_blend != Some(info.blend))
                    || (info.uses_stencil && info.pipe_op != last_stencil_op)
                    || info.dynamic_offsets != last_dynamic_offsets.as_slice();
                if need_rebind {
                    let tmp_pipe: wgpu::RenderPipeline;
                    let custom_pipe: Option<Arc<wgpu::RenderPipeline>> = if use_custom {
                        let mat = info.custom_material.as_ref().unwrap();
                        match ctx.gpu.ensure_material_pipeline(
                            mat,
                            MaterialTarget::Shape,
                            ctx.sample_count,
                            ctx.alpha_to_coverage,
                            ctx.per_sample,
                            info.has_ds,
                            info.uses_stencil,
                            if info.uses_stencil {
                                info.pipe_op.min(4)
                            } else {
                                0
                            },
                            crate::gpu::ShapeVertexLayout::Mesh,
                            Self::material_blends(
                                &mut material_blends,
                                info.blend,
                                info.target_blends,
                            ),
                        ) {
                            Ok(p) => Some(p),
                            Err(err) => {
                                log::warn!(
                                    "custom material pipeline unavailable (mesh layout): {err}"
                                );
                                None
                            }
                        }
                    } else {
                        None
                    };
                    let use_custom_pipe = custom_pipe.is_some();
                    let pipe: &wgpu::RenderPipeline = if let Some(p) = custom_pipe.as_ref() {
                        p
                    } else if info.uses_stencil {
                        tmp_pipe = ctx.gpu.ensure_stencil_pipeline(
                            ctx.sample_count,
                            ctx.alpha_to_coverage,
                            ctx.per_sample,
                            info.geometry,
                            info.pipe_op.min(4),
                            info.blend,
                            info.target_blends.len().max(1) as u32,
                        );
                        &tmp_pipe
                    } else {
                        tmp_pipe = ctx.gpu.ensure_pipeline(
                            ctx.sample_count,
                            ctx.alpha_to_coverage,
                            ctx.per_sample,
                            info.has_ds,
                            info.geometry,
                            info.blend,
                            info.target_blends.len().max(1) as u32,
                        );
                        &tmp_pipe
                    };
                    pass.set_pipeline(pipe);
                    pass.set_bind_group(0, camera_bg, &[]);
                    pass.set_bind_group(2, engine_bg, &[]);
                    if use_custom_pipe && let Some(bg) = custom_bg.as_ref() {
                        pass.set_bind_group(3, bg, &info.dynamic_offsets);
                    }
                    if !info.segments.is_empty() {
                        pass.set_vertex_buffer(0, ctx.vertex_buf.expect("vertex buffer").slice(..));
                        pass.set_index_buffer(
                            ctx.index_buf.expect("index buffer").slice(..),
                            wgpu::IndexFormat::Uint32,
                        );
                    }
                    shapes_bound = true;
                    last_custom_ptr = custom_ptr;
                    last_geometry = Some(info.geometry);
                    last_blend = Some(info.blend);
                    last_stencil_op = info.pipe_op;
                    last_dynamic_offsets.copy_from_slice(info.dynamic_offsets);
                }
                if info.uses_stencil {
                    pass.set_stencil_reference(info.stencil_ref);
                }
                for seg in info.segments {
                    pass.set_bind_group(1, &seg.bind_group, &[]);
                    Self::sync_blend_constant(pass, seg.blend, seg.blend_constant);
                    pass.draw_indexed(
                        seg.ndx_start..seg.ndx_start + seg.ndx_count,
                        info.base_vertex,
                        0..1,
                    );
                    shape_draw_calls += 1;
                }
                if !info.instances.is_empty() {
                    let custom_pipe: Option<Arc<wgpu::RenderPipeline>> = if use_custom {
                        let mat = info.custom_material.as_ref().unwrap();
                        match ctx.gpu.ensure_material_pipeline(
                            mat,
                            MaterialTarget::Shape,
                            ctx.sample_count,
                            ctx.alpha_to_coverage,
                            ctx.per_sample,
                            info.has_ds,
                            info.uses_stencil,
                            if info.uses_stencil {
                                info.pipe_op.min(4)
                            } else {
                                0
                            },
                            crate::gpu::ShapeVertexLayout::SdfInstance,
                            Self::material_blends(
                                &mut material_blends,
                                info.blend,
                                info.target_blends,
                            ),
                        ) {
                            Ok(p) => Some(p),
                            Err(err) => {
                                log::warn!(
                                    "custom material pipeline unavailable (SDF instance layout): {err}"
                                );
                                None
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(custom_pipe) = custom_pipe.as_ref() {
                        pass.set_pipeline(custom_pipe);
                        pass.set_bind_group(0, camera_bg, &[]);
                    } else {
                        let instance_pipeline = ctx.gpu.ensure_instance_pipeline(
                            ctx.sample_count,
                            ctx.alpha_to_coverage,
                            ctx.per_sample,
                            info.has_ds,
                            info.uses_stencil,
                            info.pipe_op,
                            info.blend,
                            info.target_blends.len().max(1) as u32,
                        );
                        pass.set_pipeline(&instance_pipeline);
                        pass.set_bind_group(0, camera_bg, &[]);
                    }
                    for seg in info.instances {
                        pass.set_bind_group(1, &seg.bind_group, &[]);
                        pass.set_bind_group(2, engine_bg, &[]);
                        pass.set_vertex_buffer(0, ctx.gpu.instance_quad_vertex_buf.slice(..));
                        pass.set_index_buffer(
                            ctx.gpu.instance_quad_index_buf.slice(..),
                            wgpu::IndexFormat::Uint32,
                        );
                        if info.uses_stencil {
                            pass.set_stencil_reference(info.stencil_ref);
                        }
                        Self::sync_blend_constant(pass, seg.blend, seg.blend_constant);
                        pass.draw_indexed(
                            0..6,
                            0,
                            seg.instance_start..seg.instance_start + seg.instance_count,
                        );
                        shape_draw_calls += 1;
                    }
                    shapes_bound = false;
                    last_geometry = None;
                }
                if !info.geo_instances.is_empty() {
                    let custom_pipe: Option<Arc<wgpu::RenderPipeline>> = if use_custom {
                        let mat = info.custom_material.as_ref().unwrap();
                        match ctx.gpu.ensure_material_pipeline(
                            mat,
                            MaterialTarget::Shape,
                            ctx.sample_count,
                            ctx.alpha_to_coverage,
                            ctx.per_sample,
                            info.has_ds,
                            info.uses_stencil,
                            if info.uses_stencil {
                                info.pipe_op.min(4)
                            } else {
                                0
                            },
                            crate::gpu::ShapeVertexLayout::GeoInstance,
                            Self::material_blends(
                                &mut material_blends,
                                info.blend,
                                info.target_blends,
                            ),
                        ) {
                            Ok(p) => Some(p),
                            Err(err) => {
                                log::warn!(
                                    "custom material pipeline unavailable (geo instance layout): {err}"
                                );
                                None
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(custom_pipe) = custom_pipe.as_ref() {
                        pass.set_pipeline(custom_pipe);
                        pass.set_bind_group(0, camera_bg, &[]);
                    } else {
                        let geo_pipeline = ctx.gpu.ensure_geo_instance_pipeline(
                            ctx.sample_count,
                            ctx.alpha_to_coverage,
                            ctx.per_sample,
                            info.has_ds,
                            info.uses_stencil,
                            info.pipe_op,
                            info.blend,
                            info.target_blends.len().max(1) as u32,
                        );
                        pass.set_pipeline(&geo_pipeline);
                        pass.set_bind_group(0, camera_bg, &[]);
                    }
                    for seg in info.geo_instances {
                        pass.set_bind_group(1, &seg.bind_group, &[]);
                        pass.set_bind_group(2, engine_bg, &[]);
                        pass.set_vertex_buffer(
                            0,
                            ctx.geo_template_vbuf
                                .expect("geo template vertex buffer")
                                .slice(..),
                        );
                        pass.set_vertex_buffer(
                            1,
                            ctx.geo_instance_buf.expect("geo instance buffer").slice(..),
                        );
                        pass.set_index_buffer(
                            ctx.geo_template_ibuf
                                .expect("geo template index buffer")
                                .slice(..),
                            wgpu::IndexFormat::Uint32,
                        );
                        if info.uses_stencil {
                            pass.set_stencil_reference(info.stencil_ref);
                        }
                        Self::sync_blend_constant(pass, seg.blend, seg.blend_constant);
                        pass.draw_indexed(
                            seg.template_index_start..seg.template_index_start + seg.index_count,
                            seg.template_vertex_start as i32,
                            seg.geo_instance_start..seg.geo_instance_start + seg.geo_instance_count,
                        );
                        shape_draw_calls += 1;
                    }
                    shapes_bound = false;
                    last_geometry = None;
                }
                if !info.particles.is_empty() {
                    let custom_pipe: Option<Arc<wgpu::RenderPipeline>> = if use_custom_particles {
                        let mat = info.custom_material.as_ref().unwrap();
                        match ctx.gpu.ensure_material_pipeline(
                            mat,
                            MaterialTarget::Shape,
                            ctx.sample_count,
                            ctx.alpha_to_coverage,
                            ctx.per_sample,
                            info.has_ds,
                            info.uses_stencil,
                            if info.uses_stencil {
                                info.pipe_op.min(4)
                            } else {
                                0
                            },
                            crate::gpu::ShapeVertexLayout::Particle,
                            Self::material_blends(
                                &mut material_blends,
                                info.blend,
                                info.target_blends,
                            ),
                        ) {
                            Ok(p) => Some(p),
                            Err(err) => {
                                log::warn!(
                                    "custom material pipeline unavailable (particle layout): {err}"
                                );
                                None
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(custom_pipe) = custom_pipe.as_ref() {
                        pass.set_pipeline(custom_pipe);
                        pass.set_bind_group(0, camera_bg, &[]);
                    } else {
                        let particle_pipeline = ctx.gpu.ensure_particle_pipeline(
                            ctx.sample_count,
                            ctx.alpha_to_coverage,
                            ctx.per_sample,
                            info.has_ds,
                            info.uses_stencil,
                            info.pipe_op,
                            info.blend,
                            info.target_blends.len().max(1) as u32,
                        );
                        pass.set_pipeline(&particle_pipeline);
                        pass.set_bind_group(0, camera_bg, &[]);
                    }
                    for seg in info.particles {
                        pass.set_bind_group(1, &seg.bind_group, &[]);
                        pass.set_bind_group(2, engine_bg, &[]);
                        pass.set_vertex_buffer(0, ctx.gpu.instance_quad_vertex_buf.slice(..));
                        pass.set_vertex_buffer(
                            1,
                            ctx.particle_buf.expect("particle buffer").slice(..),
                        );
                        pass.set_index_buffer(
                            ctx.gpu.instance_quad_index_buf.slice(..),
                            wgpu::IndexFormat::Uint32,
                        );
                        if info.uses_stencil {
                            pass.set_stencil_reference(info.stencil_ref);
                        }
                        Self::sync_blend_constant(pass, seg.blend, seg.blend_constant);
                        pass.draw_indexed(
                            0..6,
                            0,
                            seg.particle_start..seg.particle_start + seg.particle_count,
                        );
                        shape_draw_calls += 1;
                    }
                    shapes_bound = false;
                    last_geometry = None;
                }
            }
        }

        shape_draw_calls
    }

    fn sync_blend_constant(
        pass: &mut wgpu::RenderPass,
        blend: wgpu::BlendState,
        constant: wgpu::Color,
    ) {
        if blend.color.uses_constant() || blend.alpha.uses_constant() {
            pass.set_blend_constant(constant);
        }
    }

    /// 组装 custom material 的逐颜色目标 blend 清单：索引 0 用本段画笔 `blend`，
    /// 其余目标沿用 `RenderTarget` 自身声明的 blend（单目标时长度 = 1）。
    pub(crate) fn material_blends<'a>(
        out: &'a mut Vec<Option<wgpu::BlendState>>,
        base: wgpu::BlendState,
        target_blends: &[Option<wgpu::BlendState>],
    ) -> &'a [Option<wgpu::BlendState>] {
        out.clear();
        out.push(Some(base));
        if target_blends.len() > 1 {
            out.extend_from_slice(&target_blends[1..]);
        }
        out.as_slice()
    }

    /// 清空本批供下一帧复用：各缓冲只归零长度、保留容量（本批自身**无 children**时零堆分配；
    /// 已 `push_child` 的子树不会被复用——`self.children.clear()` 会 drop 全部子 batch
    /// （含它们的缓冲容量），跨帧复用子树需调用方持有并重填（见 [`DrawBatch::new`]），
    /// 画笔状态重置回与 [`DrawBatch::new`] 一致的默认值，transform 表重种单位阵。
    pub fn clear(&mut self) {
        self.vertices.clear();
        self.indices.clear();
        self.texts.clear();
        self.bind_group = None;
        self.text_texture_view = None;
        self.texture_segments.clear();
        self.instance_data.clear();
        self.instance_texture_segments.clear();
        self.particles.clear();
        self.particle_texture_segments.clear();
        self.geo_instances.clear();
        self.geo_instance_texture_segments.clear();
        self.geo_templates.clear();
        self.geo_template_vertices.clear();
        self.geo_template_indices.clear();
        self.geo_template_map.clear();
        self.shape_commands.clear();
        self.shape_texture_generation = 0;
        self.shape_mesh_end = 0;
        self.transform = None;
        self.view = Transform::IDENTITY;
        self.clock = ClockIndex::ZERO;
        self.sdf_feather = Some(1.0); // 与 new() 一致：SDF 路径
        self.color = crate::color::colors::WHITE;
        self.uv = UvRect::default();
        self.polygon_edges.clear();
        self.edge_templates.clear();
        self.ramps.clear();
        self.ramp_map.clear();
        seed_identity_transform_table(&mut self.transform_table, &mut self.transform_map);
        self.has_sdf = false;
        self.cached_transform_index = None;
        self.children.clear();
        self.clips_children = false;
        self.clip_self = false;
        self.inherit = InheritFromParent::NONE;
        self.area_include = None;
        self.area_exclude = None;
        self.bounds = Some(None);
        self.scissor = None;
        self.text_clip = None;
        self.custom_material = None;
        self.blend_state = wgpu::BlendState::ALPHA_BLENDING;
        self.blend_constant = wgpu::Color::TRANSPARENT;
        self.dynamic_offsets.clear();
        self.preserve_order = true;
        self.merge_geo_templates = false;
        self.merge_instance_states = false;
    }
    pub fn to_area(&self) -> Area {
        if (self.vertices.is_empty() || self.indices.is_empty())
            && self.instance_data.is_empty()
            && self.geo_instances.is_empty()
        {
            return Area::Empty;
        }
        let mut vertices = self.vertices.clone();
        let mut indices = self.indices.clone();
        for instance in &self.instance_data {
            let base = vertices.len() as u32;
            let [x0, y0, x1, y1] = instance.bounds;
            let [ux0, uy0, ux1, uy1] = instance.uv_bounds;
            let [u0, v0, u1, v1] = instance.uv_rect;
            for (x, y) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1)] {
                let u = u0 + (x - ux0) / (ux1 - ux0) * (u1 - u0);
                let v = v0 + (y - uy0) / (uy1 - uy0) * (v1 - v0);
                let mut vertex = Vertex::new_uv_xform(
                    x,
                    y,
                    u,
                    v,
                    crate::color::Color::new(
                        instance.color[0],
                        instance.color[1],
                        instance.color[2],
                        instance.color[3],
                    ),
                    instance.transform_index,
                );
                vertex.sdf_params = instance.sdf_params;
                vertex.sdf_type = instance.sdf_type;
                vertex.sdf_feather = instance.sdf_feather;
                vertex.sdf_extra = instance.sdf_extra;
                vertices.push(vertex);
            }
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
        for instance in &self.geo_instances {
            if let Some(template) = self.geo_template_by_start(instance.template_vertex_start) {
                let base = vertices.len() as u32;
                let tvs = template.vertex_start as usize;
                let color = crate::color::Color::new(
                    instance.color[0],
                    instance.color[1],
                    instance.color[2],
                    instance.color[3],
                );
                for gv in &self.geo_template_vertices[tvs..tvs + template.vertex_count as usize] {
                    vertices.push(Vertex::new_uv_xform(
                        gv.position[0],
                        gv.position[1],
                        gv.uv[0],
                        gv.uv[1],
                        color,
                        instance.transform_index,
                    ));
                }
                let tis = template.index_start as usize;
                for &idx in &self.geo_template_indices[tis..tis + template.index_count as usize] {
                    indices.push(base + (idx - template.vertex_start));
                }
            }
        }
        Area::geom(AreaGeom {
            vertices,
            indices,
            transform_table: self.transform_table.clone(),
            polygon_edges: self.polygon_edges.clone(),
            has_sdf: self.has_sdf,
            sdf_feather: self.sdf_feather,
        })
    }

    /// 有效可见区：`include.unwrap_or(Full) \ exclude.unwrap_or(Empty)`；皆 None 则 `None`。
    pub fn effective_area(&self) -> Option<Area> {
        effective_area(self.area_include.as_ref(), self.area_exclude.as_ref())
    }

    /// 本 batch 实际使用的裁剪路径（纯查询，不推进任何渲染状态）。
    ///
    /// 优先级与 `Renderer::draw` 一致：Area → scissor（显式 / auto）→
    /// `clips_children` 的 stencil mask → 无裁剪。
    /// `Scissor::clips_self` 反映自身内容是否**真的**被裁（`clip_self` 且自身有内容）。
    pub fn clip_path(&self) -> ClipPath {
        let has_area = matches!(&self.effective_area(), Some(a) if !a.is_empty());
        if has_area {
            return ClipPath::AreaStencil;
        }
        let has_geom = !self.vertices.is_empty()
            || !self.instance_data.is_empty()
            || !self.geo_instances.is_empty()
            || !self.particles.is_empty();
        let has_own_draw = has_geom || !self.texts.entries.is_empty();
        if self.uses_scissor_path(false)
            && let Some(rect) = self.scissor.or_else(|| self.auto_scissor())
        {
            return ClipPath::Scissor {
                rect,
                automatic: self.scissor.is_none(),
                clips_self: self.clip_self && has_own_draw,
            };
        }
        if self.clips_children && has_geom {
            ClipPath::Stencil
        } else {
            ClipPath::None
        }
    }

    /// 从 `transform_table` 取 index 对应列（越界 → 单位阵）。
    #[inline]
    pub(crate) fn table_cols_at(table: &[f32], idx: u32) -> ([f32; 3], [f32; 3], [f32; 3]) {
        let base = idx as usize * 12;
        if base + 12 > table.len() {
            return ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]);
        }
        let t = &table[base..base + 12];
        ([t[0], t[1], 0.0], [t[4], t[5], 0.0], [t[8], t[9], 1.0])
    }

    /// 顶点局部坐标 × 表内矩阵 → 世界坐标。
    #[inline]
    pub(crate) fn world_xy(table: &[f32], idx: u32, lx: f32, ly: f32) -> (f32, f32) {
        let (c0, c1, c2) = Self::table_cols_at(table, idx);
        (
            c0[0] * lx + c1[0] * ly + c2[0],
            c0[1] * lx + c1[1] * ly + c2[1],
        )
    }

    /// 计算本 batch 自身在**世界（绝对逻辑）空间**的 AABB。
    /// 含形状顶点 + 文字近似框（pos / 字号）；不含子节点。
    /// 按 `transform_index` 查表，不用画笔 `current_matrix`。
    pub(crate) fn compute_own_world_aabb(&self) -> Option<Rect> {
        let mut w_min_x = f32::INFINITY;
        let mut w_max_x = f32::NEG_INFINITY;
        let mut w_min_y = f32::INFINITY;
        let mut w_max_y = f32::NEG_INFINITY;
        let mut any = false;
        let expand = |w_min_x: &mut f32,
                      w_max_x: &mut f32,
                      w_min_y: &mut f32,
                      w_max_y: &mut f32,
                      wx: f32,
                      wy: f32| {
            if wx < *w_min_x {
                *w_min_x = wx;
            }
            if wx > *w_max_x {
                *w_max_x = wx;
            }
            if wy < *w_min_y {
                *w_min_y = wy;
            }
            if wy > *w_max_y {
                *w_max_y = wy;
            }
        };
        for v in &self.vertices {
            any = true;
            let (wx, wy) = Self::world_xy(
                &self.transform_table,
                v.transform_index,
                v.position[0],
                v.position[1],
            );
            expand(
                &mut w_min_x,
                &mut w_max_x,
                &mut w_min_y,
                &mut w_max_y,
                wx,
                wy,
            );
        }
        for instance in &self.instance_data {
            any = true;
            let [x0, y0, x1, y1] = instance.bounds;
            for (x, y) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1)] {
                let (wx, wy) =
                    Self::world_xy(&self.transform_table, instance.transform_index, x, y);
                expand(
                    &mut w_min_x,
                    &mut w_max_x,
                    &mut w_min_y,
                    &mut w_max_y,
                    wx,
                    wy,
                );
            }
        }
        for p in &self.particles {
            any = true;
            let (px, py, hw, hh) = (p.pos_size[0], p.pos_size[1], p.pos_size[2], p.pos_size[3]);
            // 静态（无旋转＋尺寸不放大）走紧盒，省 hypot；否则外接圆保守。
            // grow 用 abs().max(1.0)：NaN 消毒为 1.0（culling 侧；VS 照旧）。
            let grow = p.end_rgba_size[3].abs().max(1.0);
            let (bx, by) = if p.motion2[3] == 0.0 && grow == 1.0 {
                (hw, hh)
            } else {
                let r = hw.hypot(hh) * grow;
                (r, r)
            };
            let mut pts = [
                (px - bx, py - by),
                (px + bx, py - by),
                (px + bx, py + by),
                (px - bx, py + by),
                (px, py),
                (px, py),
                (px, py),
                (px, py),
            ];
            let mut n = 4;
            if p.vel_time[3] > 0.0 {
                // 有限寿命：终点框也纳入。不阻尼走线性（无 exp）；阻尼/重力走闭式解＋
                // 曲线余量（g=0 时余量为 0）。不朽且运动的粒子只用出生框——会误裁剪，
                // 届时请用手动 bounds（见 `draw_particles`）。
                let life = p.vel_time[3];
                let (ex, ey) = if p.motion2[0] == 0.0 && p.motion2[1] == 0.0 && p.motion2[2] == 0.0
                {
                    (px + p.vel_time[0] * life, py + p.vel_time[1] * life)
                } else {
                    let tr = crate::particle::integrate_travel(
                        [p.vel_time[0], p.vel_time[1]],
                        p.motion2[0],
                        [p.motion2[1], p.motion2[2]],
                        life,
                    );
                    (px + tr[0], py + tr[1])
                };
                // 曲线相对弦的最大偏离不超抛物线项：终点框加保守余量。
                let m = 0.5 * p.motion2[1].hypot(p.motion2[2]) * life * life;
                let (exx, eyy) = (bx + m, by + m);
                pts[4] = (ex - exx, ey - eyy);
                pts[5] = (ex + exx, ey - eyy);
                pts[6] = (ex + exx, ey + eyy);
                pts[7] = (ex - exx, ey + eyy);
                n = 8;
            }
            for (x, y) in pts[..n].iter().copied() {
                let (wx, wy) = Self::world_xy(&self.transform_table, p.transform_index, x, y);
                expand(
                    &mut w_min_x,
                    &mut w_max_x,
                    &mut w_min_y,
                    &mut w_max_y,
                    wx,
                    wy,
                );
            }
        }
        for instance in &self.geo_instances {
            if let Some(template) = self.geo_template_by_start(instance.template_vertex_start) {
                any = true;
                let tvs = template.vertex_start as usize;
                for gv in &self.geo_template_vertices[tvs..tvs + template.vertex_count as usize] {
                    let (wx, wy) = Self::world_xy(
                        &self.transform_table,
                        instance.transform_index,
                        gv.position[0],
                        gv.position[1],
                    );
                    expand(
                        &mut w_min_x,
                        &mut w_max_x,
                        &mut w_min_y,
                        &mut w_max_y,
                        wx,
                        wy,
                    );
                }
            }
        }
        // 文字：逻辑 pos + 近似行高/宽（未 shape 前保守估计，避免纯文字被误裁）
        for entry in &self.texts.entries {
            any = true;
            let p = entry.pos();
            let ti = entry.transform_index();
            let fs = entry.approx_font_size();
            // 行数估算：Normal 按 max_width 折行；Parts/Stable 永远单行
            let lines = entry.approx_line_count();
            // 宽：用 max_width（若设）或自然宽度（Parts/Stable 无 max_width 概念）
            let tw = entry.approx_width();
            let th = lines as f32 * fs * 1.25;
            // 叠加 TextOverride.transform（与 prepare_texts 中 phys_transform_index_with_override 一致）
            let (mc0, mc1, mc2) = match entry.override_().transform.as_ref() {
                Some(ov) => {
                    let base = ti as usize * 12;
                    let m = if base + 12 <= self.transform_table.len() {
                        let t = &self.transform_table[base..base + 12];
                        Transform::matrix(t[0], t[4], t[1], t[5], t[8], t[9])
                    } else {
                        Transform::IDENTITY
                    };
                    let composed = m.then(ov);
                    composed.to_cols()
                }
                None => Self::table_cols_at(&self.transform_table, ti),
            };
            for (lx, ly) in [
                (p.x, p.y),
                (p.x + tw, p.y),
                (p.x, p.y + th),
                (p.x + tw, p.y + th),
            ] {
                let wx = mc0[0] * lx + mc1[0] * ly + mc2[0];
                let wy = mc0[1] * lx + mc1[1] * ly + mc2[1];
                expand(
                    &mut w_min_x,
                    &mut w_max_x,
                    &mut w_min_y,
                    &mut w_max_y,
                    wx,
                    wy,
                );
            }
        }
        if !any || w_min_x > w_max_x {
            return None;
        }
        Some(Rect::new(
            w_min_x,
            w_min_y,
            w_max_x - w_min_x,
            w_max_y - w_min_y,
        ))
    }

    /// flatten / draw 共用：是否走 scissor 代替本层 stencil Push。
    /// - 显式 `scissor`：独立于 `clips_children`
    /// - auto-scissor（单矩形检测）：仍要求 `clips_children=true`
    pub(crate) fn uses_scissor_path(&self, has_area: bool) -> bool {
        if has_area {
            return false;
        }
        self.scissor.is_some() || (self.clips_children && self.auto_scissor().is_some())
    }

    /// 检测 batch 自身是否只含一个**几何**轴对齐矩形（4 顶点 + 无旋转）。
    /// SDF 四顶点 AABB 不走 scissor（圆/圆角等须 stencil）。
    /// 世界位置来自顶点 `transform_index`（非画笔）。
    /// 同时支持 geo-instance 模板路径（`sdf_feather=None` 时 4v/6i 矩形模板）。
    pub(crate) fn auto_scissor(&self) -> Option<Rect> {
        // SDF 填充也是 4v/6i 外接框 → 禁止 auto-scissor，否则圆裁成方
        if self.has_sdf || self.sdf_feather.is_some() {
            return None;
        }
        if !self.geo_instances.is_empty() {
            return self.auto_scissor_geo();
        }
        if self.vertices.len() != 4 || self.indices.len() != 6 {
            return None;
        }
        if self.vertices.iter().any(|v| v.sdf_type != 0) {
            return None;
        }
        let ti = self.vertices[0].transform_index;
        if self.vertices.iter().any(|v| v.transform_index != ti) {
            return None;
        }
        let (c0, c1, _c2) = Self::table_cols_at(&self.transform_table, ti);
        // 表内线性部分无旋转/倾斜（b=c1[0], c=c0[1]）
        if c1[0].abs() > 1e-6 || c0[1].abs() > 1e-6 {
            return None;
        }
        let mut worlds: [(f32, f32); 4] = [(0.0, 0.0); 4];
        for (i, v) in self.vertices.iter().enumerate() {
            worlds[i] = Self::world_xy(&self.transform_table, ti, v.position[0], v.position[1]);
        }
        let w_min_x = worlds.iter().map(|p| p.0).fold(f32::INFINITY, f32::min);
        let w_max_x = worlds.iter().map(|p| p.0).fold(f32::NEG_INFINITY, f32::max);
        let w_min_y = worlds.iter().map(|p| p.1).fold(f32::INFINITY, f32::min);
        let w_max_y = worlds.iter().map(|p| p.1).fold(f32::NEG_INFINITY, f32::max);
        // 四角应对应轴对齐 AABB 的四个角
        let corners = [
            (w_min_x, w_min_y),
            (w_max_x, w_min_y),
            (w_max_x, w_max_y),
            (w_min_x, w_max_y),
        ];
        let mut found = [false; 4];
        for &(wx, wy) in &worlds {
            let matched = corners
                .iter()
                .position(|&(cx, cy)| (wx - cx).abs() < 1e-4 && (wy - cy).abs() < 1e-4);
            match matched {
                Some(i) => found[i] = true,
                None => return None,
            }
        }
        if !found.iter().all(|&x| x) {
            return None;
        }
        Some(Rect::new(
            w_min_x,
            w_min_y,
            w_max_x - w_min_x,
            w_max_y - w_min_y,
        ))
    }

    /// geo-instance 模板路径的 auto-scissor：单个实例 + 4v/6i 矩形模板 + 无旋转。
    pub(crate) fn auto_scissor_geo(&self) -> Option<Rect> {
        if self.geo_instances.len() != 1 {
            return None;
        }
        let instance = &self.geo_instances[0];
        let template = self
            .geo_templates
            .iter()
            .find(|t| t.vertex_start == instance.template_vertex_start)?;
        if template.vertex_count != 4 || template.index_count != 6 {
            return None;
        }
        let tvs = template.vertex_start as usize;
        let ti = instance.transform_index;
        let (c0, c1, _c2) = Self::table_cols_at(&self.transform_table, ti);
        if c1[0].abs() > 1e-6 || c0[1].abs() > 1e-6 {
            return None;
        }
        let mut worlds: [(f32, f32); 4] = [(0.0, 0.0); 4];
        for (i, gv) in self.geo_template_vertices[tvs..tvs + 4].iter().enumerate() {
            worlds[i] = Self::world_xy(&self.transform_table, ti, gv.position[0], gv.position[1]);
        }
        let w_min_x = worlds.iter().map(|p| p.0).fold(f32::INFINITY, f32::min);
        let w_max_x = worlds.iter().map(|p| p.0).fold(f32::NEG_INFINITY, f32::max);
        let w_min_y = worlds.iter().map(|p| p.1).fold(f32::INFINITY, f32::min);
        let w_max_y = worlds.iter().map(|p| p.1).fold(f32::NEG_INFINITY, f32::max);
        let corners = [
            (w_min_x, w_min_y),
            (w_max_x, w_min_y),
            (w_max_x, w_max_y),
            (w_min_x, w_max_y),
        ];
        let mut found = [false; 4];
        for &(wx, wy) in &worlds {
            let matched = corners
                .iter()
                .position(|&(cx, cy)| (wx - cx).abs() < 1e-4 && (wy - cy).abs() < 1e-4);
            match matched {
                Some(i) => found[i] = true,
                None => return None,
            }
        }
        if !found.iter().all(|&x| x) {
            return None;
        }
        Some(Rect::new(
            w_min_x,
            w_min_y,
            w_max_x - w_min_x,
            w_max_y - w_min_y,
        ))
    }

    /// 追加子 batch。若 `child.inherit` 有标志，先把父属性写入子（transform 作用于整棵子树）。
    pub fn push_child(&mut self, mut child: DrawBatch) {
        if child.inherit.any() {
            child.apply_inherit_from(self);
        }
        self.children.push(child);
    }

    /// 指定继承标志后追加（覆盖 `child.inherit`）。
    pub fn push_child_with(&mut self, mut child: DrawBatch, inherit: InheritFromParent) {
        child.inherit = inherit;
        self.push_child(child);
    }

    /// 按 `self.inherit` 从 `parent` 写入本节点（及 transform 时递归子树）。
    fn apply_inherit_from(&mut self, parent: &DrawBatch) {
        let flags = self.inherit;
        if flags.color {
            self.color = parent.color;
        }
        if flags.sdf_feather {
            self.sdf_feather = parent.sdf_feather;
        }
        if flags.uv {
            // 必须走 set_uv（传播到 texts.texture_state.uv 并 bump generation），
            // 与 set_uv/clear_uv 语义一致；否则子 batch 文字画笔仍默认 UV。
            self.set_uv(parent.uv.u0, parent.uv.v0, parent.uv.u1, parent.uv.v1);
        }
        if flags.transform {
            let p = parent.transform.unwrap_or(Transform::IDENTITY);
            self.left_mul_transform_tree(&p);
        }
    }

    /// 整棵子树 transform 左乘 `parent`（已画顶点的 `transform_table` + 画笔 transform）。
    /// 会改写整表含槽 0：继承后槽 0 从单位阵变为父变换（`draw_text` 默认 0 = 局部恒等 → 世界父变换）。
    fn left_mul_transform_tree(&mut self, parent: &Transform) {
        let (p0, p1, p2) = parent.to_cols();
        // 槽 0 在 new/clear 时已是单位阵；无需再因「空表」补恒等。
        let n = self.transform_table.len() / 12;
        for i in 0..n {
            let base = i * 12;
            let t = &self.transform_table[base..base + 12];
            let c0 = [t[0], t[1], 0.0];
            let c1 = [t[4], t[5], 0.0];
            let c2 = [t[8], t[9], 1.0];
            let (r0, r1, r2) = mul_affine_cols(p0, p1, p2, c0, c1, c2);
            self.transform_table[base] = r0[0];
            self.transform_table[base + 1] = r0[1];
            self.transform_table[base + 2] = 0.0;
            self.transform_table[base + 3] = 0.0;
            self.transform_table[base + 4] = r1[0];
            self.transform_table[base + 5] = r1[1];
            self.transform_table[base + 6] = 0.0;
            self.transform_table[base + 7] = 0.0;
            self.transform_table[base + 8] = r2[0];
            self.transform_table[base + 9] = r2[1];
            self.transform_table[base + 10] = 1.0;
            self.transform_table[base + 11] = 0.0;
        }
        self.rebuild_transform_map();
        let local = self.transform.unwrap_or(Transform::IDENTITY);
        self.transform = Some(parent.then(&local));
        self.cached_transform_index = None;
        for child in &mut self.children {
            child.left_mul_transform_tree(parent);
        }
    }

    fn rebuild_transform_map(&mut self) {
        self.transform_map.clear();
        let n = self.transform_table.len() / 12;
        for i in 0..n {
            let base = i * 12;
            let t = &self.transform_table[base..base + 12];
            let c0 = [t[0], t[1], 0.0];
            let c1 = [t[4], t[5], 0.0];
            let c2 = [t[8], t[9], 1.0];
            let key = transform_key(c0, c1, c2);
            self.transform_map.entry(key).or_insert(i as u32);
        }
    }

    /// 本节点或任意子孙是否含形状/文字。
    pub fn has_drawable_content(&self) -> bool {
        !self.vertices.is_empty()
            || !self.instance_data.is_empty()
            || !self.geo_instances.is_empty()
            || !self.texts.entries.is_empty()
            || self.children.iter().any(Self::has_drawable_content)
    }

    /// 当前 batch 的等效 shape 顶点数（GPU 端最终输出），用于诊断和统计。
    ///
    /// = `mesh_vertices + instances * 4 + particles * 4 + Σ geo 模板顶点数`
    ///
    /// - **mesh path**：每个 shape 推送 4 顶点 unit quad（CPU 端）。
    /// - **instance path**：CPU 端只推送 1 个 `InstanceData`（112 字节），
    ///   GPU 渲染时用 1 个共享 quad × N instances = `N * 4` 顶点。
    /// - **particle path**：CPU 端只推送 1 个 `ParticleInstance`（152B），
    ///   GPU 渲染时同样 `N * 4` 顶点（VS 按 time 积分）。
    /// - **geo-instance path**：CPU 端只推送 1 个 `GeoInstance` + 共享模板顶点，
    ///   每个实例渲染模板的全部顶点；模板顶点数按实例重复计数。
    ///
    /// 不包含子 batch 与文字。如果想看 CPU 端实际推送量，调用
    /// [`Self::shape_stats`]。
    pub fn shape_vertex_count(&self) -> usize {
        let mut count =
            self.vertices.len() + self.instance_data.len() * 4 + self.particles.len() * 4;
        for instance in &self.geo_instances {
            if let Some(template) = self.geo_template_by_start(instance.template_vertex_start) {
                count += template.vertex_count as usize;
            }
        }
        count
    }

    /// 两段式诊断：CPU mesh 顶点数 / instance 参数数 / geo-instance 参数数 / 粒子数。
    /// draw call 数见渲染器 [`crate::render::Renderer::last_draw_calls`]。
    pub fn shape_stats(&self) -> ShapeStats {
        ShapeStats {
            mesh_vertices: self.vertices.len(),
            sdf_instances: self.instance_data.len(),
            geo_instances: self.geo_instances.len(),
            geo_templates: self.geo_templates.len(),
            geo_template_vertices: self.geo_template_vertices.len(),
            particles: self.particles.len(),
        }
    }

    /// 旧 API：返回 `Some(batch)` / `None`（Pop）。已由 [`Self::flatten_events`] 取代；
    /// 仅供 tests 中验证 Push/Pop 顺序使用。
    #[cfg(test)]
    pub(crate) fn flatten_with_pop<'a>(&'a self, out: &mut Vec<Option<&'a DrawBatch>>) {
        out.push(Some(self));
        let child_start = out.len();
        for child in &self.children {
            child.flatten_with_pop(out);
        }
        if self.clips_children && out.len() > child_start {
            out.push(None);
        }
    }

    /// 扩展版：额外为有 effective Area 的 batch 输出 AreaSetup（子树前）/ AreaCleanup（子树后）。
    /// 每个 AreaStencilOp 展平为独立 event，复用 shape 路径渲染。
    /// empty Area 不发 AreaSetup/AreaCleanup。
    ///
    /// `level` 是本 batch 的「祖先 stencil level」：
    ///   - cover 在 `level` 处写，area 内 level → level+1
    ///   - erase 在 `level+1` 处写，恢复 level
    ///   - 若自身有 Area，子树看到 level+1（content level）
    ///   - 若自身有 Area 且 clips_children，Push 在 level+1，子看 level+2
    ///
    /// `aabb_map` 是 pre-pass 计算的子树 AABB 表（`compute_subtree_aabb`）。
    ///   bounds 优先 > map 内子树 AABB > 自身顶点
    ///
    /// `view` 是祖先累计视图（`Transform::IDENTITY` 起始），子树左乘继承；
    /// `view_map` 按 batch 指针记录本 batch **有效视图**（祖先 × 自身），
    /// 供 draw 阶段对 `transform_table` 左乘（几何与文字共用）。
    pub(crate) fn flatten_events<'a>(
        &'a self,
        out: &mut Vec<DrawEvent<'a>>,
        level: u32,
        viewport: Option<Rect>,
        aabb_map: &FxHashMap<usize, Option<Rect>>,
        view: &Transform,
        view_map: &mut FxHashMap<usize, Transform>,
    ) {
        // 有效视图 = 祖先累计 view × 自身 view（左乘，子树继承）。
        let eff_view = view.then(&self.view);
        view_map.insert(self as *const DrawBatch as *const () as usize, eff_view);

        // Culling: 跳过屏外子树。
        // map 命中项已由 `compute_subtree_aabb` 仿射到视图空间，不再左乘视图；
        // 手动 bounds 与自身顶点 fallback 是世界空间，需按 eff_view 仿射。
        if let Some(vp) = viewport {
            let (v0, v1, v2) = eff_view.to_cols();
            let effective = match self.bounds {
                None => None,
                Some(None) => {
                    let key = self as *const DrawBatch as *const () as usize;
                    match aabb_map.get(&key).copied().flatten() {
                        Some(b) => Some(b),
                        None => self
                            .compute_own_world_aabb()
                            .map(|b| affine_rect_bounds(&b, v0, v1, v2)),
                    }
                }
                Some(Some(b)) => Some(affine_rect_bounds(&b, v0, v1, v2)),
            };
            if let Some(b) = effective
                && !vp.intersects(&b)
            {
                return;
            }
        }

        let area = self.effective_area();
        let has_area = matches!(&area, Some(a) if !a.is_empty());
        let use_scissor = self.uses_scissor_path(has_area);
        let effective_clip = if use_scissor {
            self.scissor.or_else(|| self.auto_scissor())
        } else {
            None
        };
        if let Some(a) = &area
            && !a.is_empty()
        {
            let mut ops = Vec::new();
            a.compile_cover(level, &mut ops);
            for op in ops {
                out.push(DrawEvent::AreaOp { op, is_setup: true });
            }
        }
        // 与 draw 阶段 `compute_stencil_at_level` 的 has_geom 一致：geo-instance
        // 路径（sdf_feather=None 的默认几何）与粒子也算有几何，否则 clips_children
        // 的纯实例 batch 只 Push 不 Pop，clip_depth 泄漏。
        let has_geom = !self.vertices.is_empty()
            || !self.instance_data.is_empty()
            || !self.geo_instances.is_empty()
            || !self.particles.is_empty();
        // scissor 作用域：默认只包子节点；`clip_self` 时连自身内容一起包。
        let has_own_draw = has_geom || !self.texts.entries.is_empty();
        let wraps_self = self.clip_self && has_own_draw;
        let scissor_active = use_scissor && (wraps_self || !self.children.is_empty());
        if scissor_active
            && wraps_self
            && let Some(r) = effective_clip
        {
            out.push(DrawEvent::ScissorPush(r));
        }
        out.push(DrawEvent::Batch(self));
        // 子树 stencil base（与 draw 的 content_level 抬升一致）：
        // Area cover → +1；clips_children 且走 stencil Push → 再 +1；scissor 不抬 stencil。
        let child_level = level
            + (has_area as u32)
            + if self.clips_children && !use_scissor && has_geom {
                1
            } else {
                0
            };
        // `clip_self=false` 时 scissor 只包住子节点；无子则不发 Push/Pop
        if scissor_active
            && !wraps_self
            && let Some(r) = effective_clip
        {
            out.push(DrawEvent::ScissorPush(r));
        }
        for child in &self.children {
            child.flatten_events(out, child_level, viewport, aabb_map, &eff_view, view_map);
        }
        if scissor_active {
            out.push(DrawEvent::ScissorPop);
        } else if self.clips_children && has_geom && !use_scissor {
            // 与 draw Push 成对：即使子全被 cull 也要 Pop，避免 clip_depth 泄漏
            out.push(DrawEvent::StencilPop);
        }
        if has_area
            && let Some(a) = area
            && !a.is_empty()
        {
            let mut ops = Vec::new();
            // cover 把 level 抬到 level+1；erase 在 level+1 上 Dec 回 level。
            a.compile_erase(level + 1, &mut ops);
            for op in ops {
                out.push(DrawEvent::AreaOp {
                    op,
                    is_setup: false,
                });
            }
        }
    }

    /// 旧版：前序 DFS 扁平面板（无 Pop 事件，树内不含 `clips_children` 时等价）。
    #[allow(dead_code)]
    pub(crate) fn walk_preorder<'a>(&'a self, out: &mut Vec<&'a DrawBatch>) {
        out.push(self);
        for child in &self.children {
            child.walk_preorder(out);
        }
    }

    /// 设置画笔颜色（后续 `draw_*(…, None)` 使用）。
    pub fn set_color(&mut self, color: crate::color::Color) {
        self.color = color;
    }

    /// 当前画笔颜色。
    #[inline]
    pub fn color(&self) -> crate::color::Color {
        self.color
    }

    /// 当前 SDF 柔边宽度。
    #[inline]
    pub fn sdf_feather(&self) -> Option<f32> {
        self.sdf_feather
    }

    /// 设置 SDF 柔边宽度：`Some(f)` = SDF 路径（f 为柔边像素），`None` = 几何路径。
    /// 内部纯赋值，shape 端无副作用。
    #[inline]
    pub fn set_sdf_feather(&mut self, value: Option<f32>) {
        self.sdf_feather = value;
    }

    /// 当前批次使用的 GPU 时间线。
    #[inline]
    pub fn clock(&self) -> ClockIndex {
        self.clock
    }

    /// 设置本批次的 GPU 时间线（`ClockIndex::ZERO` = 默认钟）。
    ///
    /// 只改这一个 batch：`draw` 时按它把 group 0 绑到该时钟自己的相机 uniform
    /// （投影/dpi 相同、`time_secs` 不同）。默认钟不额外绑定、不额外写 buffer。
    #[inline]
    pub fn set_clock(&mut self, clock: ClockIndex) {
        self.clock = clock;
    }

    /// 旧名，等价于 [`Self::set_clock`]。
    ///
    /// 字段已改名为 `clock`：时间线现在**对所有绘制生效**，不再只是粒子的属性。
    #[deprecated(note = "改用 set_clock：时间线对所有绘制生效，不再只影响粒子")]
    #[inline]
    pub fn set_particle_clock(&mut self, clock: ClockIndex) {
        self.clock = clock;
    }

    /// 清除 SDF 柔边（设为 `None`），走几何路径。
    #[inline]
    pub fn clear_sdf_feather(&mut self) {
        self.sdf_feather = None;
    }

    /// 当前自定义材质。`None` = 内置管线。
    #[inline]
    pub fn custom_material(&self) -> Option<&Arc<Material>> {
        self.custom_material.as_ref()
    }

    /// 设置自定义材质：`Some(mat)` = 后续 shape 走该材质；`None` = 内置。
    /// 每个 shape 在 draw 时捕获当前材质，批内可自由切换。
    #[inline]
    pub fn set_custom_material(&mut self, material: Option<Arc<Material>>) {
        self.custom_material = material;
    }

    /// 清除自定义材质（设为 `None`），后续 shape 走内置管线。
    #[inline]
    pub fn clear_custom_material(&mut self) {
        self.custom_material = None;
    }

    /// 当前混合状态（默认 `ALPHA_BLENDING`）。
    #[inline]
    pub fn blend_state(&self) -> wgpu::BlendState {
        self.blend_state
    }

    /// 设置混合状态（画笔状态机）：后续 shape/text 走此 `wgpu::BlendState`。
    /// 只影响之后 record 的内容（已录的冻结了旧值）；不同 blend 不合并 draw call。
    #[inline]
    pub fn set_blend_state(&mut self, state: wgpu::BlendState) {
        self.blend_state = state;
        self.texts.set_blend_state(state);
    }

    /// 清除混合状态（回到 `ALPHA_BLENDING`）。
    #[inline]
    pub fn clear_blend_state(&mut self) {
        self.blend_state = wgpu::BlendState::ALPHA_BLENDING;
        self.texts.set_blend_state(wgpu::BlendState::ALPHA_BLENDING);
    }

    /// 当前 blend 常量（默认透明黑）。
    #[inline]
    pub fn blend_constant(&self) -> wgpu::Color {
        self.blend_constant
    }

    /// 设置 blend 常量（`Constant`/`OneMinusConstant` 系数用；`wgpu::Color`，f64）。
    /// 同 blend 一起逐 shape/text 冻结。
    #[inline]
    pub fn set_blend_constant(&mut self, constant: wgpu::Color) {
        self.blend_constant = constant;
        self.texts.set_blend_constant(constant);
    }

    /// 当前 UV 子区域。
    #[inline]
    pub fn uv(&self) -> UvRect {
        self.uv
    }

    #[inline]
    fn invalidate_transform_cache(&mut self) {
        self.cached_transform_index = None;
    }

    /// 在临时应用共享覆盖后执行 `f`，结束时自动恢复 batch 画笔状态（不写回）。
    ///
    /// `BatchOverride` 为 `ShapeOverride` 去重并集 + `text_clip`：
    /// `uv`/`bind_group`/`color`/`transform` 在形状与文字间共享（同一 `DrawBatch`
    /// 状态机），`sdf_feather` 仅形状，`text_clip` 仅文字。
    /// 构造按集合覆盖：`BatchOverride::default().shape(s).text(t)` 用对应 `Some` 字段
    /// 覆盖并集，`sdf_feather`/`text_clip` 只动独有位。
    pub fn with_override<R>(
        &mut self,
        ov: BatchOverride,
        f: impl FnOnce(&mut Self, crate::color::Color) -> R,
    ) -> R {
        if ov.color.is_none()
            && ov.sdf_feather.is_none()
            && ov.uv.is_none()
            && ov.transform.is_none()
            && ov.bind_group.is_none()
            && ov.text_clip.is_none()
        {
            return f(self, self.color);
        }
        let saved_color = self.color;
        let saved_feather = self.sdf_feather;
        let saved_uv = self.uv;
        let saved_transform = self.transform;
        let saved_xform_cache = self.cached_transform_index;
        let saved_bind_group = self.bind_group.clone();
        let tex_overridden = ov.bind_group.is_some();
        let uv_overridden = ov.uv.is_some();
        let saved_text_clip = self.text_clip;
        let saved_text_state = self.texts.texture_state.clone();

        if let Some(c) = ov.color {
            self.color = c;
        }
        // Some(None)=几何, Some(Some(f))=SDF；外层 None=保持
        if let Some(feather) = ov.sdf_feather {
            self.sdf_feather = feather;
        }
        if let Some(uv) = ov.uv {
            self.uv = uv;
            self.texts.set_uv_state(uv);
        }
        if let Some(t) = ov.transform {
            self.set_transform(t);
        }
        // Some(None)=白纹理, Some(Some(bg))=绑定；外层 None=保持
        if let Some(bg) = ov.bind_group {
            self.add_texture_segment(self.bind_group.clone());
            self.add_instance_texture_segment(self.bind_group.clone());
            self.add_particle_texture_segment(self.bind_group.clone());
            self.add_geo_instance_texture_segment(self.bind_group.clone());
            self.advance_shape_texture_generation();
            self.bind_group = bg.clone();
            // 同步文字 batch 贴图：共享 uv/bind_group
            self.texts.set_bind_group_state(bg.clone());
            self.text_texture_view = None;
        }
        if let Some(clip) = ov.text_clip {
            self.text_clip = clip;
        }

        let color = self.color;
        let result = f(self, color);

        if tex_overridden {
            // 含 clear（None）：必须封段，否则后续/本段顶点会落到 trailing 用恢复后的贴图
            self.add_texture_segment(self.bind_group.clone());
            self.add_instance_texture_segment(self.bind_group.clone());
            self.add_particle_texture_segment(self.bind_group.clone());
            self.add_geo_instance_texture_segment(self.bind_group.clone());
            self.advance_shape_texture_generation();
            self.bind_group = saved_bind_group;
            self.texts.texture_state = saved_text_state.clone();
            // 恢复后需 bump generation 以分离后续文字段
            self.texts.texture_state.generation =
                self.texts.texture_state.generation.wrapping_add(1);
        } else if uv_overridden {
            self.texts.texture_state = saved_text_state.clone();
            self.texts.texture_state.generation =
                self.texts.texture_state.generation.wrapping_add(1);
        }
        self.color = saved_color;
        self.sdf_feather = saved_feather;
        self.uv = saved_uv;
        self.transform = saved_transform;
        self.cached_transform_index = saved_xform_cache;
        self.text_clip = saved_text_clip;
        result
    }

    /// 设置平移（屏幕坐标）。
    pub fn set_position(&mut self, x: f32, y: f32) {
        let mut t = self.transform.unwrap_or_default();
        t.x = x;
        t.y = y;
        self.transform = Some(t);
        self.invalidate_transform_cache();
    }

    /// 设置旋转弧度（顺时针）。保留当前 scale，默认绕 (0,0)，用 `set_pivot` 指定旋转中心。
    pub fn set_rad(&mut self, rad: f32) {
        let mut t = self.transform.unwrap_or_default();
        let old_sx = (t.a * t.a + t.b * t.b).sqrt();
        let old_sy = (t.c * t.c + t.d * t.d).sqrt();
        // 旧尺度为 0 时无法用乘法按比例重建 → 退化为绝对 sx/sy=1。
        // 调用者本意"设旋转"，因此 scale 不重要（仅形状可见性，不影响旋转本身）。
        let (sx, sy) = if old_sx > 0.0 && old_sy > 0.0 {
            (old_sx, old_sy)
        } else {
            (1.0, 1.0)
        };
        let (c, s) = (rad.cos(), rad.sin());
        t.a = sx * c;
        t.b = -sx * s;
        t.c = sy * s;
        t.d = sy * c;
        self.transform = Some(t);
        self.invalidate_transform_cache();
    }

    /// 设置旋转角度（度，顺时针）。等价于 `set_rad(deg.to_radians())`。
    pub fn set_deg(&mut self, deg: f32) {
        self.set_rad(deg.to_radians());
    }

    /// 设置旋转中心（形状局部坐标）。
    pub fn set_pivot(&mut self, px: f32, py: f32) {
        let mut t = self.transform.unwrap_or_default();
        t.px = px;
        t.py = py;
        self.transform = Some(t);
        self.invalidate_transform_cache();
    }

    /// 设置缩放（1.0 = 原始大小）。保留当前旋转角度。
    pub fn set_scale(&mut self, sx: f32, sy: f32) {
        let mut t = self.transform.unwrap_or_default();
        let old_sx = (t.a * t.a + t.b * t.b).sqrt();
        let old_sy = (t.c * t.c + t.d * t.d).sqrt();
        // 旧尺度为 0：增量乘法永远保持 0；改为按当前角度绝对重建
        // 这样 `set_scale(0,0); set_scale(1,1)` 之类链式调用可恢复。
        if old_sx > 0.0 && old_sy > 0.0 {
            let kx = sx / old_sx;
            let ky = sy / old_sy;
            t.a *= kx;
            t.b *= kx;
            t.c *= ky;
            t.d *= ky;
        } else {
            // 从 (a,b,c,d) 推角度；零缩放时角度=0
            let angle = if old_sx > 0.0 { (-t.b).atan2(t.a) } else { 0.0 };
            let (c, s) = (angle.cos(), angle.sin());
            t.a = sx * c;
            t.b = -sx * s;
            t.c = sy * s;
            t.d = sy * c;
        }
        self.transform = Some(t);
        self.invalidate_transform_cache();
    }

    /// 设置完整变换（替换当前笔刷变换）。
    pub fn set_transform(&mut self, t: Transform) {
        self.transform = Some(t);
        self.invalidate_transform_cache();
    }

    /// 直接设置原始 3x3 仿射矩阵（6 个有效分量），pivot 归零。
    /// 矩阵列主序：`[a b tx; c d ty; 0 0 1]`。
    pub fn set_matrix(&mut self, a: f32, b: f32, c: f32, d: f32, tx: f32, ty: f32) {
        self.set_transform(Transform::matrix(a, b, c, d, tx, ty));
    }

    /// 公转变换：绕轨道中心 `(cx, cy)` 的圆周上运动，同时绕自身 pivot `(px, py)` 自转。
    pub fn orbit_transform(
        &mut self,
        cx: f32,
        cy: f32,
        orbit_radius: f32,
        orbit_angle: f32,
        px: f32,
        py: f32,
        self_rotation: f32,
        sx: f32,
        sy: f32,
    ) {
        let x = cx + orbit_angle.cos() * orbit_radius;
        let y = cy + orbit_angle.sin() * orbit_radius;
        self.set_transform(Transform::trs(x, y, px, py, self_rotation, sx, sy));
    }

    /// 清除变换，后续形状以原始坐标绘制。
    pub fn clear_transform(&mut self) {
        self.transform = None;
        self.invalidate_transform_cache();
    }

    /// 叠加平移（世界空间），在当前变换基础上移动 (dx, dy)。
    pub fn translate(&mut self, dx: f32, dy: f32) {
        let mut t = self.transform.unwrap_or_default();
        t.x += dx;
        t.y += dy;
        self.transform = Some(t);
        self.invalidate_transform_cache();
    }

    /// 叠加旋转（弧度，顺时针）。在当前变换基础上右乘 R(delta)，即绕局部原点旋转。
    pub fn rotate_rad(&mut self, rad: f32) {
        let mut t = self.transform.unwrap_or_default();
        let (c, s) = (rad.cos(), rad.sin());
        // M' = M * R(delta)，右乘旋转（局部空间）
        let a = t.a * c + t.b * s;
        let b = -t.a * s + t.b * c;
        let c2 = t.c * c + t.d * s;
        let d = -t.c * s + t.d * c;
        t.a = a;
        t.b = b;
        t.c = c2;
        t.d = d;
        self.transform = Some(t);
        self.invalidate_transform_cache();
    }

    /// 叠加旋转（度，顺时针）。等价于 `rotate_rad(deg.to_radians())`。
    pub fn rotate_deg(&mut self, deg: f32) {
        self.rotate_rad(deg.to_radians());
    }

    /// 叠加缩放（局部空间）。在当前变换基础上右乘 S(sx, sy)。
    pub fn scale_by(&mut self, sx: f32, sy: f32) {
        let mut t = self.transform.unwrap_or_default();
        // M' = M * S(sx, sy)，右乘缩放（局部空间）
        t.a *= sx;
        t.b *= sy;
        t.c *= sx;
        t.d *= sy;
        self.transform = Some(t);
        self.invalidate_transform_cache();
    }

    /// 叠加任意仿射矩阵（局部空间右乘），pivot 归零。
    /// 矩阵列主序：`[a b tx; c d ty; 0 0 1]`。
    pub fn apply_matrix(&mut self, a: f32, b: f32, c: f32, d: f32, tx: f32, ty: f32) {
        let mut t = self.transform.unwrap_or_default();
        // M' = M * N，右乘（局部空间）
        let new_a = t.a * a + t.b * c;
        let new_b = t.a * b + t.b * d;
        let new_x = t.a * tx + t.b * ty + t.x;
        let new_c = t.c * a + t.d * c;
        let new_d = t.c * b + t.d * d;
        let new_y = t.c * tx + t.d * ty + t.y;
        t.a = new_a;
        t.b = new_b;
        t.c = new_c;
        t.d = new_d;
        t.x = new_x;
        t.y = new_y;
        t.px = 0.0;
        t.py = 0.0;
        self.transform = Some(t);
        self.invalidate_transform_cache();
    }

    /// 获取当前变换矩阵列（无 transform 时返回恒等矩阵）。
    pub(crate) fn current_matrix(&self) -> ([f32; 3], [f32; 3], [f32; 3]) {
        match self.transform {
            Some(t) => t.to_cols(),
            None => ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
        }
    }

    /// 将矩阵注册到 transform_table 并返回 local index（batch 内去重）。
    ///
    /// **index 0 保留给单位矩阵**（见 [`seed_identity_transform_table`]）。
    /// 恒等变换命中 map 直接返回 0；新矩阵从 1 起分配。
    pub(crate) fn register_transform(&mut self, c0: [f32; 3], c1: [f32; 3], c2: [f32; 3]) -> u32 {
        // 6 个有意义的 f32 构成 key：col0.xy, col1.xy, col2.xy
        // col0.z=0, col1.z=0, col2.z=1 恒不变
        let key = transform_key(c0, c1, c2);
        let next_idx = (self.transform_table.len() / 12) as u32;
        let idx = *self.transform_map.entry(key).or_insert_with(|| {
            // mat3x3 在 storage buffer 中每列 vec4-padded（16 字节对齐）
            self.transform_table.extend_from_slice(&[
                c0[0], c0[1], 0.0, 0.0, // col0 (a, c, 0, _pad)
                c1[0], c1[1], 0.0, 0.0, // col1 (b, d, 0, _pad)
                c2[0], c2[1], 1.0, 0.0, // col2 (tx, ty, 1, _pad)
            ]);
            next_idx
        });
        self.cached_transform_index = Some(idx);
        idx
    }

    /// 当前 transform 的 local index（同一形状的多顶点应共用一次调用）。
    /// 连续绘制且 transform 未变时命中缓存，跳过 hash。
    pub(crate) fn current_transform_index(&mut self) -> u32 {
        if let Some(idx) = self.cached_transform_index {
            return idx;
        }
        let (c0, c1, c2) = self.current_matrix();
        let idx = self.register_transform(c0, c1, c2);
        self.cached_transform_index = Some(idx);
        idx
    }

    /// 标记 batch 含 SDF 顶点（走 SDF pipeline）。
    pub(crate) fn note_sdf(&mut self) {
        self.has_sdf = true;
    }

    /// 添加单个顶点（自动应用当前 transform，索引查表）。
    pub fn push_vertex(&mut self, x: f32, y: f32, color: crate::color::Color) {
        let idx = self.current_transform_index();
        self.vertices
            .push(Vertex::new_uv_xform(x, y, 0.0, 0.0, color, idx));
    }

    /// 添加 SDF 顶点（自动应用当前 transform，索引查表）。
    /// 坐标和 SDF 参数应处于同一局部空间。
    pub fn push_sdf_vertex(
        &mut self,
        x: f32,
        y: f32,
        u: f32,
        v: f32,
        color: crate::color::Color,
        params: [f32; 4],
        ty: u32,
        feather: f32,
    ) {
        let idx = self.current_transform_index();
        let mut vert = Vertex::new_uv_xform(x, y, u, v, color, idx);
        vert.sdf_params = params;
        vert.sdf_type = ty;
        vert.sdf_feather = feather;
        self.has_sdf = true;
        self.vertices.push(vert);
    }

    /// 添加带 UV 的顶点（自动应用当前 transform，索引查表）。
    pub fn push_vertex_uv(&mut self, x: f32, y: f32, u: f32, v: f32, color: crate::color::Color) {
        let idx = self.current_transform_index();
        self.vertices
            .push(Vertex::new_uv_xform(x, y, u, v, color, idx));
    }

    pub(crate) fn record_mesh_command(&mut self, start: u32, geometry: bool) {
        let end = self.indices.len() as u32;
        if end <= start {
            return;
        }
        if start > self.shape_mesh_end {
            let gap_geometry = self.mesh_range_is_geometry(self.shape_mesh_end, start);
            self.shape_commands.push(BatchShapeCommand::Mesh {
                ndx_start: self.shape_mesh_end,
                ndx_count: start - self.shape_mesh_end,
                bind_group: self.bind_group.clone(),
                texture_generation: self.shape_texture_generation,
                geometry: gap_geometry,
                material: self.custom_material.clone(),
                blend: self.blend_state,
                blend_constant: self.blend_constant,
            });
        }
        if let Some(BatchShapeCommand::Mesh {
            ndx_start,
            ndx_count,
            texture_generation,
            geometry: last_geometry,
            material: last_material,
            blend: last_blend,
            blend_constant: last_constant,
            ..
        }) = self.shape_commands.last_mut()
            && *texture_generation == self.shape_texture_generation
            && *last_geometry == geometry
            && *ndx_start + *ndx_count == start
            && last_material.as_ref().map(Arc::as_ptr)
                == self.custom_material.as_ref().map(Arc::as_ptr)
            && *last_blend == self.blend_state
            && *last_constant == self.blend_constant
        {
            *ndx_count += end - start;
            self.shape_mesh_end = end;
            return;
        }
        self.shape_commands.push(BatchShapeCommand::Mesh {
            ndx_start: start,
            ndx_count: end - start,
            bind_group: self.bind_group.clone(),
            texture_generation: self.shape_texture_generation,
            geometry,
            material: self.custom_material.clone(),
            blend: self.blend_state,
            blend_constant: self.blend_constant,
        });
        self.shape_mesh_end = end;
    }

    pub(crate) fn record_pending_mesh_command(&mut self) {
        let start = self.shape_mesh_end;
        let end = self.indices.len() as u32;
        if start >= end {
            return;
        }
        let geometry = self.mesh_range_is_geometry(start, end);
        self.record_mesh_command(start, geometry);
    }

    fn mesh_range_is_geometry(&self, start: u32, end: u32) -> bool {
        self.indices[start as usize..end as usize]
            .iter()
            .all(|&index| {
                self.vertices
                    .get(index as usize)
                    .is_some_and(|v| v.sdf_type == 0)
            })
    }

    pub(crate) fn shape_commands_valid(&self) -> bool {
        if self.shape_mesh_end > self.indices.len() as u32 {
            return false;
        }
        self.shape_commands.iter().all(|command| match command {
            BatchShapeCommand::Mesh {
                ndx_start,
                ndx_count,
                ..
            } => {
                let end = ndx_start.saturating_add(*ndx_count);
                end <= self.indices.len() as u32
                    && self.indices[*ndx_start as usize..end as usize]
                        .iter()
                        .all(|&index| index < self.vertices.len() as u32)
            }
            BatchShapeCommand::Instances {
                instance_start,
                instance_count,
                ..
            } => {
                if instance_start.saturating_add(*instance_count) > self.instance_data.len() as u32
                {
                    return false;
                }
                let edge_count = self.polygon_edges.len() / 4;
                self.instance_data
                    [*instance_start as usize..(*instance_start + *instance_count) as usize]
                    .iter()
                    .all(|inst| {
                        if crate::render::sdf_uses_polygon_edges(inst.sdf_type) {
                            let s = inst.sdf_params[0] as usize;
                            let c = inst.sdf_params[1] as usize;
                            s.saturating_add(c) <= edge_count
                        } else {
                            true
                        }
                    })
            }
            BatchShapeCommand::Particles {
                particle_start,
                particle_count,
                ..
            } => particle_start.saturating_add(*particle_count) <= self.particles.len() as u32,
            BatchShapeCommand::GeoInstances {
                geo_instance_start,
                geo_instance_count,
                ..
            } => {
                if geo_instance_start.saturating_add(*geo_instance_count)
                    > self.geo_instances.len() as u32
                {
                    return false;
                }
                // 校验引用的模板索引仍在 geo_template_indices 内
                self.geo_instances[*geo_instance_start as usize
                    ..(geo_instance_start + geo_instance_count) as usize]
                    .iter()
                    .all(|g| {
                        let s = g.template_index_start as usize;
                        s + g.index_count as usize <= self.geo_template_indices.len()
                    })
            }
        })
    }

    fn record_instance_command(&mut self, start: u32) {
        self.record_pending_mesh_command();
        let end = self.instance_data.len() as u32;
        if end <= start {
            return;
        }
        if let Some(BatchShapeCommand::Instances {
            instance_start,
            instance_count,
            texture_generation,
            material: last_material,
            blend: last_blend,
            blend_constant: last_constant,
            ..
        }) = self.shape_commands.last_mut()
            && *texture_generation == self.shape_texture_generation
            && *instance_start + *instance_count == start
            && last_material.as_ref().map(Arc::as_ptr)
                == self.custom_material.as_ref().map(Arc::as_ptr)
            && *last_blend == self.blend_state
            && *last_constant == self.blend_constant
        {
            *instance_count += end - start;
            return;
        }
        self.shape_commands.push(BatchShapeCommand::Instances {
            instance_start: start,
            instance_count: end - start,
            bind_group: self.bind_group.clone(),
            texture_generation: self.shape_texture_generation,
            material: self.custom_material.clone(),
            blend: self.blend_state,
            blend_constant: self.blend_constant,
        });
    }

    pub(crate) fn record_particle_command(&mut self, start: u32) {
        self.record_pending_mesh_command();
        let end = self.particles.len() as u32;
        if end <= start {
            return;
        }
        if let Some(BatchShapeCommand::Particles {
            particle_start,
            particle_count,
            texture_generation,
            material: last_material,
            blend: last_blend,
            blend_constant: last_constant,
            ..
        }) = self.shape_commands.last_mut()
            && *texture_generation == self.shape_texture_generation
            && *particle_start + *particle_count == start
            && last_material.as_ref().map(Arc::as_ptr)
                == self.custom_material.as_ref().map(Arc::as_ptr)
            && *last_blend == self.blend_state
            && *last_constant == self.blend_constant
        {
            *particle_count += end - start;
            return;
        }
        self.shape_commands.push(BatchShapeCommand::Particles {
            particle_start: start,
            particle_count: end - start,
            bind_group: self.bind_group.clone(),
            texture_generation: self.shape_texture_generation,
            material: self.custom_material.clone(),
            blend: self.blend_state,
            blend_constant: self.blend_constant,
        });
    }

    /// 几何模板去重：key 命中返回已存模板，否则追加并登记。
    /// 返回模板（顶点/索引在 batch 模板表内的偏移 + 数量）。
    pub(crate) fn ensure_geo_template(
        &mut self,
        key: u64,
        vertices: Vec<GeoVertex>,
        indices: Vec<u32>,
    ) -> GeoTemplate {
        if let Some(&index) = self.geo_template_map.get(&key) {
            return self.geo_templates[index as usize];
        }
        let vertex_start = self.geo_template_vertices.len() as u32;
        let index_start = self.geo_template_indices.len() as u32;
        let index_count = indices.len() as u32;
        let vertex_count = vertices.len() as u32;
        self.geo_template_vertices.extend_from_slice(&vertices);
        self.geo_template_indices.extend_from_slice(&indices);
        let template = GeoTemplate {
            vertex_start,
            index_start,
            index_count,
            vertex_count,
        };
        let slot = self.geo_templates.len() as u32;
        self.geo_templates.push(template);
        self.geo_template_map.insert(key, slot);
        template
    }

    /// 按 `template_vertex_start` 取模板（`O(log T)`）。
    /// `geo_templates` 的 `vertex_start` 由 [`Self::ensure_geo_template`] 严格单调递增追加
    /// （`pub(crate)` 无外部改动点，不变量由单点维护），故可用 `partition_point` 二分。
    pub(crate) fn geo_template_by_start(&self, vertex_start: u32) -> Option<&GeoTemplate> {
        let i = self
            .geo_templates
            .partition_point(|t| t.vertex_start < vertex_start);
        self.geo_templates
            .get(i)
            .filter(|t| t.vertex_start == vertex_start)
    }

    /// 追加几何实例：引用模板 + 每实例 color/transform/uv 子矩形。
    pub(crate) fn push_geo_instance(
        &mut self,
        template: GeoTemplate,
        color: crate::color::Color,
        transform_index: u32,
        uv_rect: [f32; 4],
    ) {
        let start = self.geo_instances.len() as u32;
        self.geo_instances.push(GeoInstance {
            template_vertex_start: template.vertex_start,
            template_index_start: template.index_start,
            index_count: template.index_count,
            color: [color.r, color.g, color.b, color.a],
            transform_index,
            uv_rect,
            _pad: [0, 0],
        });
        self.record_geo_instance_command(start);
    }

    /// 几何模板生成 + 实例化（`draw_shape` 几何模式热路径）。
    ///
    /// `key` 只含**形状参数**（不含 uv）：模板顶点存归一化 uv（0..1），真正的 uv
    /// 区间由实例的 `uv_rect` 给 ⇒ 同一形状、不同 uv 子区域的实例共用模板、合批成
    /// 一次 draw（下游"按不透明包围盒/矩形分解绘制"就靠这条）。
    /// 命中缓存：跳过整个网格生成，仅推一个实例（CPU 节省的核心）。未命中：暂时接管
    /// `vertices`/`indices`，运行原 mesh 发射器捕获几何，再剥掉 color/transform
    /// 转成模板登记。
    ///
    /// 复用原 mesh 发射器意味着模板与 mesh 路径几何**逐位一致**，无分叉。
    pub(crate) fn geo_emit_template(
        &mut self,
        key: u64,
        emit: impl FnOnce(&mut Self),
        color: crate::color::Color,
    ) {
        let uv_rect = [self.uv.u0, self.uv.v0, self.uv.u1, self.uv.v1];
        if let Some(&slot) = self.geo_template_map.get(&key) {
            let template = self.geo_templates[slot as usize];
            let transform_index = self.current_transform_index();
            self.push_geo_instance(template, color, transform_index, uv_rect);
            return;
        }
        let saved_vertices = std::mem::take(&mut self.vertices);
        let saved_indices = std::mem::take(&mut self.indices);
        emit(self);
        let captured_vertices = std::mem::replace(&mut self.vertices, saved_vertices);
        let captured_indices = std::mem::replace(&mut self.indices, saved_indices);
        if captured_vertices.is_empty() || captured_indices.is_empty() {
            return;
        }
        // 发射器内部已调用 `current_transform_index()` 并缓存；此处复用。
        let transform_index = self.current_transform_index();
        // 捕获到的 uv 一定是本实例 uv 区间的线性映射：把区间归一化成 0..1，
        // 原区间留给实例，模板于是与 uv 无关。
        let mut uv_min = [f32::INFINITY; 2];
        let mut uv_max = [f32::NEG_INFINITY; 2];
        for v in &captured_vertices {
            uv_min[0] = uv_min[0].min(v.uv[0]);
            uv_min[1] = uv_min[1].min(v.uv[1]);
            uv_max[0] = uv_max[0].max(v.uv[0]);
            uv_max[1] = uv_max[1].max(v.uv[1]);
        }
        let (du, dv) = (uv_max[0] - uv_min[0], uv_max[1] - uv_min[1]);
        let mut geo_vertices = Vec::with_capacity(captured_vertices.len());
        for v in captured_vertices {
            let uv = if du > 0.0 && dv > 0.0 {
                [(v.uv[0] - uv_min[0]) / du, (v.uv[1] - uv_min[1]) / dv]
            } else {
                // 退化（单像素/零尺寸 uv）：保持原样，实例按整张处理。
                [0.0, 0.0]
            };
            geo_vertices.push(GeoVertex {
                position: v.position,
                uv,
            });
        }
        let template = self.ensure_geo_template(key, geo_vertices, captured_indices);
        self.push_geo_instance(template, color, transform_index, uv_rect);
    }

    fn record_geo_instance_command(&mut self, start: u32) {
        self.record_pending_mesh_command();
        let end = self.geo_instances.len() as u32;
        if end <= start {
            return;
        }
        if let Some(BatchShapeCommand::GeoInstances {
            geo_instance_start,
            geo_instance_count,
            template_vertex_start,
            template_index_start,
            index_count,
            texture_generation,
            material: last_material,
            blend: last_blend,
            blend_constant: last_constant,
            ..
        }) = self.shape_commands.last_mut()
        {
            let cur = self.geo_instances[start as usize];
            if *texture_generation == self.shape_texture_generation
                && *geo_instance_start + *geo_instance_count == start
                && *template_vertex_start == cur.template_vertex_start
                && *template_index_start == cur.template_index_start
                && *index_count == cur.index_count
                && last_material.as_ref().map(Arc::as_ptr)
                    == self.custom_material.as_ref().map(Arc::as_ptr)
                && *last_blend == self.blend_state
                && *last_constant == self.blend_constant
            {
                *geo_instance_count += end - start;
                return;
            }
        }
        let cur = self.geo_instances[start as usize];
        self.shape_commands.push(BatchShapeCommand::GeoInstances {
            geo_instance_start: start,
            geo_instance_count: end - start,
            template_vertex_start: cur.template_vertex_start,
            template_index_start: cur.template_index_start,
            index_count: cur.index_count,
            bind_group: self.bind_group.clone(),
            texture_generation: self.shape_texture_generation,
            material: self.custom_material.clone(),
            blend: self.blend_state,
            blend_constant: self.blend_constant,
        });
    }

    pub(crate) fn advance_shape_texture_generation(&mut self) {
        self.shape_texture_generation = self.shape_texture_generation.wrapping_add(1);
    }

    fn edge_template_hash(kind: EdgeTemplateKind, points: &[(f32, f32)]) -> u64 {
        let mut hash: u64 = match kind {
            EdgeTemplateKind::Polygon => 0x9e37_79b9_7f4a_7c15,
            EdgeTemplateKind::LineChain => 0xc2b2_ae3d_27d4_eb4f,
        };
        for &(x, y) in points {
            for bits in [x.to_bits(), y.to_bits()] {
                hash ^= bits as u64;
                hash = hash.wrapping_mul(0x100_0000_01b3);
                hash ^= hash >> 32;
            }
        }
        hash ^ points.len() as u64
    }

    fn edge_template_matches(
        template: &EdgeTemplate,
        kind: EdgeTemplateKind,
        points: &[(f32, f32)],
    ) -> bool {
        template.kind == kind
            && template.point_bits.len() == points.len() * 2
            && template
                .point_bits
                .chunks_exact(2)
                .zip(points)
                .all(|(bits, &(x, y))| bits[0] == x.to_bits() && bits[1] == y.to_bits())
    }

    fn reuse_edge_template(
        &mut self,
        hash: u64,
        kind: EdgeTemplateKind,
        points: &[(f32, f32)],
    ) -> Option<(u32, u32)> {
        let (template_index, start, count, valid) = {
            let templates = self.edge_templates.get(&hash)?;
            let (index, template) = templates
                .iter()
                .enumerate()
                .find(|(_, template)| Self::edge_template_matches(template, kind, points))?;
            let count = (template.edges.len() / 4) as u32;
            let range = template.start as usize * 4..(template.start + count) as usize * 4;
            (
                index,
                template.start,
                count,
                self.polygon_edges.get(range) == Some(template.edges.as_ref()),
            )
        };
        if valid {
            return Some((start, count));
        }

        let edges = self.edge_templates[&hash][template_index].edges.clone();
        let start = (self.polygon_edges.len() / 4) as u32;
        self.polygon_edges.extend_from_slice(&edges);
        self.edge_templates.get_mut(&hash).unwrap()[template_index].start = start;
        Some((start, count))
    }

    fn insert_edge_template(
        &mut self,
        hash: u64,
        kind: EdgeTemplateKind,
        points: &[(f32, f32)],
        edges: Vec<f32>,
    ) -> (u32, u32) {
        let start = (self.polygon_edges.len() / 4) as u32;
        let count = (edges.len() / 4) as u32;
        self.polygon_edges.extend_from_slice(&edges);
        let point_bits = points
            .iter()
            .flat_map(|&(x, y)| [x.to_bits(), y.to_bits()])
            .collect::<Vec<_>>()
            .into_boxed_slice();
        self.edge_templates
            .entry(hash)
            .or_default()
            .push(EdgeTemplate {
                kind,
                point_bits,
                edges: edges.into_boxed_slice(),
                start,
            });
        (start, count)
    }

    fn intern_polygon_edges(&mut self, points: &[(f32, f32)]) -> Option<(u32, u32)> {
        let hash = Self::edge_template_hash(EdgeTemplateKind::Polygon, points);
        if let Some(range) = self.reuse_edge_template(hash, EdgeTemplateKind::Polygon, points) {
            return Some(range);
        }
        let mut edges = Vec::with_capacity(points.len() * 4);
        for i in 0..points.len() {
            let a = points[i];
            let b = points[(i + 1) % points.len()];
            let dx = b.0 - a.0;
            let dy = b.1 - a.1;
            let len = (dx * dx + dy * dy).sqrt();
            if len < 0.001 {
                continue;
            }
            let nx = -dy / len;
            let ny = dx / len;
            edges.extend_from_slice(&[nx, ny, nx * a.0 + ny * a.1, 0.0]);
        }
        if edges.len() < 12 {
            return None;
        }
        Some(self.insert_edge_template(hash, EdgeTemplateKind::Polygon, points, edges))
    }

    fn intern_line_chain_edges(&mut self, points: &[(f32, f32)]) -> Option<(u32, u32)> {
        let hash = Self::edge_template_hash(EdgeTemplateKind::LineChain, points);
        if let Some(range) = self.reuse_edge_template(hash, EdgeTemplateKind::LineChain, points) {
            return Some(range);
        }
        let closed = points.len() > 2
            && (points[0].0 - points[points.len() - 1].0).abs() < 0.001
            && (points[0].1 - points[points.len() - 1].1).abs() < 0.001;
        let vertex_count = if closed {
            points.len() - 1
        } else {
            points.len()
        };
        let segment_count = if closed {
            vertex_count
        } else {
            vertex_count.saturating_sub(1)
        };
        let mut edges = Vec::with_capacity(segment_count * 4);
        for i in 0..segment_count {
            let a = points[i];
            let b = points[if i + 1 < vertex_count { i + 1 } else { 0 }];
            if (b.0 - a.0).abs() + (b.1 - a.1).abs() < 0.001 {
                continue;
            }
            edges.extend_from_slice(&[a.0, a.1, b.0, b.1]);
        }
        if edges.is_empty() {
            return None;
        }
        Some(self.insert_edge_template(hash, EdgeTemplateKind::LineChain, points, edges))
    }

    /// 克隆 batch（vertices、indices、texts 完全复制，rasterizer 清空）
    pub fn clone_batch(&self) -> Self {
        Self {
            vertices: self.vertices.clone(),
            indices: self.indices.clone(),
            bind_group: self.bind_group.clone(),
            text_texture_view: self.text_texture_view.clone(),
            texture_segments: self.texture_segments.clone(),
            instance_data: self.instance_data.clone(),
            instance_texture_segments: self.instance_texture_segments.clone(),
            particles: self.particles.clone(),
            particle_texture_segments: self.particle_texture_segments.clone(),
            geo_instances: self.geo_instances.clone(),
            geo_instance_texture_segments: self.geo_instance_texture_segments.clone(),
            geo_templates: self.geo_templates.clone(),
            geo_template_vertices: self.geo_template_vertices.clone(),
            geo_template_indices: self.geo_template_indices.clone(),
            geo_template_map: self.geo_template_map.clone(),
            shape_commands: self.shape_commands.clone(),
            shape_texture_generation: self.shape_texture_generation,
            shape_mesh_end: self.shape_mesh_end,
            texts: TextEntryList::new_from_entries(&self.texts),
            transform: self.transform,
            view: self.view,
            clock: self.clock,
            sdf_feather: self.sdf_feather,
            color: self.color,
            uv: self.uv,
            polygon_edges: self.polygon_edges.clone(),
            edge_templates: self.edge_templates.clone(),
            ramps: self.ramps.clone(),
            ramp_map: self.ramp_map.clone(),
            transform_table: self.transform_table.clone(),
            transform_map: self.transform_map.clone(),
            has_sdf: self.has_sdf,
            cached_transform_index: self.cached_transform_index,
            children: self.children.iter().map(|c| c.clone_batch()).collect(),
            clips_children: self.clips_children,
            clip_self: self.clip_self,
            inherit: self.inherit,
            area_include: self.area_include.clone(),
            area_exclude: self.area_exclude.clone(),
            bounds: self.bounds,
            scissor: self.scissor,
            text_clip: self.text_clip,
            custom_material: self.custom_material.clone(),
            blend_state: self.blend_state,
            blend_constant: self.blend_constant,
            dynamic_offsets: self.dynamic_offsets.clone(),
            preserve_order: self.preserve_order,
            merge_geo_templates: self.merge_geo_templates,
            merge_instance_states: self.merge_instance_states,
        }
    }

    /// 直接设置 shape 用 bind group（高级用法）。
    /// `None` 与 [`Self::set_texture`]`(None)` 相同：后续形状走白纹理。
    ///
    /// **文字**：无法从裸 bind group 取出 view，会清空文字画笔贴图
    ///（之后 `text`/`push*` 走白 base）；需要文字贴图时请用 [`Self::set_texture`]。
    pub fn set_bind_group(&mut self, bg: Option<wgpu::BindGroup>) {
        self.record_pending_mesh_command();
        self.add_texture_segment(self.bind_group.clone());
        self.add_instance_texture_segment(self.bind_group.clone());
        self.add_particle_texture_segment(self.bind_group.clone());
        self.add_geo_instance_texture_segment(self.bind_group.clone());
        self.advance_shape_texture_generation();
        self.bind_group = bg.clone();
        self.text_texture_view = None;
        self.texts.set_bind_group_state(bg);
    }

    /// 设置 UV 子区域：后续 **shape** 顶点 UV 与之后 **text** 入队时冻结的
    /// [`crate::text::TextTextureState::uv`] 均用此范围。
    pub fn set_uv(&mut self, u0: f32, v0: f32, u1: f32, v1: f32) {
        self.uv = UvRect { u0, v0, u1, v1 };
        self.texts.set_uv_state(self.uv);
    }

    /// 恢复 UV 为全纹理 (0,0)-(1,1)（shape 与之后 text 入队画笔同步）。
    pub fn clear_uv(&mut self) {
        self.uv = UvRect::default();
        self.texts.set_uv_state(self.uv);
    }

    /// 绑定 batch 基础贴图（`Some`）或白贴图路径（`None`）。
    ///
    /// - **Shape**：同一 batch 多次切换会写入 texture segments（已画顶点归上一段）。
    /// - **Text**：同步更新文字画笔；**仅影响之后** `text` / `push*` 的条目
    ///   （入队时冻结到 [`crate::text::TextEntry::texture_state`]；按 generation 分段渲染）。
    ///
    /// 内部 shape 侧只存 `BindGroup`；文字侧另存 `TextureView` 供 glyphon base 绑定。
    pub fn set_texture(&mut self, texture: Option<&crate::texture::Texture>) {
        self.record_pending_mesh_command();
        self.add_texture_segment(self.bind_group.clone());
        self.add_instance_texture_segment(self.bind_group.clone());
        self.add_particle_texture_segment(self.bind_group.clone());
        self.add_geo_instance_texture_segment(self.bind_group.clone());
        self.advance_shape_texture_generation();
        self.bind_group = texture.map(|t| t.bind_group.clone());
        self.text_texture_view = texture.map(|t| t.view.clone());
        self.texts.set_texture_state(self.text_texture_view.clone());
    }

    /// 记录纹理段：自上次段以来的新索引归入此 bind group（`None` = 白纹理路径）。
    pub(crate) fn add_texture_segment(&mut self, bg: Option<wgpu::BindGroup>) {
        let start = self
            .texture_segments
            .last()
            .map_or(0, |s| s.ndx_start + s.ndx_count);
        let end = self.indices.len() as u32;
        if end > start {
            self.texture_segments.push(TextureSegment {
                ndx_start: start,
                ndx_count: end - start,
                bind_group: bg,
            });
        }
    }

    fn add_instance_texture_segment(&mut self, bg: Option<wgpu::BindGroup>) {
        let start = self
            .instance_texture_segments
            .last()
            .map_or(0, |s| s.instance_start + s.instance_count);
        let end = self.instance_data.len() as u32;
        if end > start {
            self.instance_texture_segments.push(InstanceTextureSegment {
                instance_start: start,
                instance_count: end - start,
                bind_group: bg,
            });
        }
    }

    /// 粒子纹理段：与 instance 段同机理，下标进 `particles` 表。
    /// 所有封 instance 段处同步封粒子段（空范围时 no-op）。
    fn add_particle_texture_segment(&mut self, bg: Option<wgpu::BindGroup>) {
        let start = self
            .particle_texture_segments
            .last()
            .map_or(0, |s| s.instance_start + s.instance_count);
        let end = self.particles.len() as u32;
        if end > start {
            self.particle_texture_segments.push(InstanceTextureSegment {
                instance_start: start,
                instance_count: end - start,
                bind_group: bg,
            });
        }
    }

    fn add_geo_instance_texture_segment(&mut self, bg: Option<wgpu::BindGroup>) {
        let start = self
            .geo_instance_texture_segments
            .last()
            .map_or(0, |s| s.instance_start + s.instance_count);
        let end = self.geo_instances.len() as u32;
        if end > start {
            self.geo_instance_texture_segments
                .push(InstanceTextureSegment {
                    instance_start: start,
                    instance_count: end - start,
                    bind_group: bg,
                });
        }
    }

    fn push_sdf_instance(
        &mut self,
        pos: Pos,
        bounds: [f32; 4],
        uv_bounds: [f32; 4],
        sdf_params: [f32; 4],
        sdf_type: u32,
        sdf_extra: [f32; 2],
        color: Option<crate::color::Color>,
    ) -> bool {
        let Some(feather) = self.sdf_feather else {
            return false;
        };
        // custom VS 必须按 SDF 实例契约读取；不支持该布局时跳过形状（不回落 mesh）。
        if let Some(material) = self.custom_material.as_ref() {
            if material.has_custom_vertex_shader()
                && !material.supports_shape_layout(ShapeVertexLayout::SdfInstance)
            {
                material.warn_unsupported_once(ShapeVertexLayout::SdfInstance);
                return true;
            }
        }
        let color = color.unwrap_or(self.color);
        if color.a == 0.0 || bounds[0] == bounds[2] || bounds[1] == bounds[3] {
            return true;
        }
        let shape_transform = Transform::translation(pos.x, pos.y);
        let composed = match self.transform {
            Some(current) => current.then(&shape_transform),
            None => shape_transform,
        };
        let saved_cache = self.cached_transform_index;
        let (c0, c1, c2) = composed.to_cols();
        let transform_index = self.register_transform(c0, c1, c2);
        self.cached_transform_index = saved_cache;
        let instance_start = self.instance_data.len() as u32;
        self.instance_data.push(InstanceData {
            bounds,
            uv_bounds,
            uv_rect: [self.uv.u0, self.uv.v0, self.uv.u1, self.uv.v1],
            color: [color.r, color.g, color.b, color.a],
            sdf_params,
            sdf_extra,
            sdf_type,
            sdf_feather: feather,
            transform_index,
            grad: 0,
            _pad2: [0, 0],
        });
        self.record_instance_command(instance_start);
        self.note_sdf();
        true
    }

    /// Add an instanced SDF rectangle.
    ///
    /// Geometry mode (`sdf_feather = None`) falls back to the ordinary mesh path.
    /// Mixed instance and mesh calls retain their original order.
    pub fn instance_rectangle(
        &mut self,
        pos: Pos,
        w: f32,
        h: f32,
        color: Option<crate::color::Color>,
    ) {
        let feather = self.sdf_feather.unwrap_or(0.0);
        if !self.push_sdf_instance(
            pos,
            [-feather, -feather, w + feather, h + feather],
            [0.0, 0.0, w, h],
            [w * 0.5, h * 0.5, w * 0.5, h * 0.5],
            2,
            [0.0, 0.0],
            color,
        ) {
            self.rectangle(pos, w, h, color);
        }
    }

    /// Add an instanced SDF circle. See [`Self::instance_rectangle`] for ordering.
    pub fn instance_circle(&mut self, pos: Pos, r: f32, color: Option<crate::color::Color>) {
        if r == 0.0 {
            return;
        }
        if !self.push_sdf_instance(
            pos,
            [-r, -r, r, r],
            [-r, -r, r, r],
            [0.0, 0.0, r, r],
            1,
            [0.0, 0.0],
            color,
        ) {
            self.circle(pos, r, color);
        }
    }

    /// Add an instanced SDF ellipse. See [`Self::instance_rectangle`] for ordering.
    pub fn instance_ellipse(
        &mut self,
        pos: Pos,
        rx: f32,
        ry: f32,
        color: Option<crate::color::Color>,
    ) {
        if rx == 0.0 || ry == 0.0 {
            return;
        }
        if !self.push_sdf_instance(
            pos,
            [-rx, -ry, rx, ry],
            [-rx, -ry, rx, ry],
            [0.0, 0.0, rx, ry],
            1,
            [0.0, 0.0],
            color,
        ) {
            self.ellipse(pos, rx, ry, color);
        }
    }

    /// Add an instanced SDF rounded rectangle.
    pub fn instance_rounded_rect(
        &mut self,
        pos: Pos,
        w: f32,
        h: f32,
        radius: f32,
        color: Option<crate::color::Color>,
    ) {
        if w == 0.0 || h == 0.0 {
            return;
        }
        let feather = self.sdf_feather.unwrap_or(0.0);
        let r = radius.min(w * 0.5).min(h * 0.5);
        if !self.push_sdf_instance(
            pos,
            [-feather, -feather, w + feather, h + feather],
            [0.0, 0.0, w, h],
            [w * 0.5, h * 0.5, w * 0.5, h * 0.5],
            2,
            [r, 0.0],
            color,
        ) {
            self.rounded_rect(pos, w, h, radius, color);
        }
    }

    /// Add an instanced SDF line in the batch's local coordinate space.
    pub fn instance_line(
        &mut self,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        thickness: f32,
        color: Option<crate::color::Color>,
    ) {
        if thickness == 0.0 {
            return;
        }
        if (x2 - x1).abs() + (y2 - y1).abs() < 0.001 {
            let saved = self.transform;
            self.transform = Some(match saved {
                Some(transform) => transform.then(&Transform::translation(x1, y1)),
                None => Transform::translation(x1, y1),
            });
            self.invalidate_transform_cache();
            self.instance_circle(Pos::ZERO, thickness * 0.5, color);
            self.transform = saved;
            self.invalidate_transform_cache();
            return;
        }
        let half = thickness * 0.5;
        let feather = self.sdf_feather.unwrap_or(0.0);
        let pad = half + feather;
        if !self.push_sdf_instance(
            Pos::ZERO,
            [
                x1.min(x2) - pad,
                y1.min(y2) - pad,
                x1.max(x2) + pad,
                y1.max(y2) + pad,
            ],
            [
                x1.min(x2) - half,
                y1.min(y2) - half,
                x1.max(x2) + half,
                y1.max(y2) + half,
            ],
            [x1, y1, x2, y2],
            3,
            [half, 0.0],
            color,
        ) {
            self.line(x1, y1, x2, y2, thickness, color);
        }
    }

    /// Add an instanced SDF triangle in the batch's local coordinate space.
    pub fn instance_triangle(
        &mut self,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        x3: f32,
        y3: f32,
        color: Option<crate::color::Color>,
    ) {
        let abx = x2 - x1;
        let aby = y2 - y1;
        let bcx = x3 - x2;
        let bcy = y3 - y2;
        let cax = x1 - x3;
        let cay = y1 - y3;
        if abx * abx + aby * aby < 0.000001
            || bcx * bcx + bcy * bcy < 0.000001
            || cax * cax + cay * cay < 0.000001
            || (abx * bcy - aby * bcx).abs() < 0.0001
        {
            return;
        }
        let feather = self.sdf_feather.unwrap_or(0.0);
        if !self.push_sdf_instance(
            Pos::ZERO,
            [
                x1.min(x2).min(x3) - feather,
                y1.min(y2).min(y3) - feather,
                x1.max(x2).max(x3) + feather,
                y1.max(y2).max(y3) + feather,
            ],
            [
                x1.min(x2).min(x3),
                y1.min(y2).min(y3),
                x1.max(x2).max(x3),
                y1.max(y2).max(y3),
            ],
            [x1, y1, x2, y2],
            4,
            [x3, y3],
            color,
        ) {
            self.triangle(x1, y1, x2, y2, x3, y3, color);
        }
    }

    /// Add an instanced SDF arc.
    pub fn instance_sector(
        &mut self,
        pos: Pos,
        r: f32,
        start_angle: f32,
        end_angle: f32,
        color: Option<crate::color::Color>,
    ) {
        if r == 0.0 || (end_angle - start_angle).abs() < 0.001 {
            return;
        }
        let feather = self.sdf_feather.unwrap_or(0.0);
        let extent = r + feather;
        if !self.push_sdf_instance(
            pos,
            [-extent, -extent, extent, extent],
            [-r, -r, r, r],
            [0.0, 0.0, r, 0.0],
            5,
            [start_angle, end_angle],
            color,
        ) {
            self.sector(pos, r, start_angle, end_angle, color);
        }
    }

    /// Add an instanced convex SDF polygon. Points must be counter-clockwise.
    pub fn instance_polygon(&mut self, points: &[(f32, f32)], color: Option<crate::color::Color>) {
        if self.sdf_feather.is_none() || points.len() < 3 {
            self.polygon(points, color);
            return;
        }
        if color.unwrap_or(self.color).a == 0.0 {
            return;
        }
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for &a in points {
            min_x = min_x.min(a.0);
            min_y = min_y.min(a.1);
            max_x = max_x.max(a.0);
            max_y = max_y.max(a.1);
        }
        let Some((start, count)) = self.intern_polygon_edges(points) else {
            return;
        };
        let feather = self.sdf_feather.unwrap();
        if !self.push_sdf_instance(
            Pos::ZERO,
            [
                min_x - feather,
                min_y - feather,
                max_x + feather,
                max_y + feather,
            ],
            [min_x, min_y, max_x, max_y],
            [start as f32, count as f32, 0.0, 0.0],
            6,
            [0.0, 0.0],
            color,
        ) {
            self.polygon(points, color);
        }
    }

    /// Add an instanced SDF line chain. Consecutive duplicate points are ignored.
    pub fn instance_line_chain(
        &mut self,
        points: &[(f32, f32)],
        thickness: f32,
        color: Option<crate::color::Color>,
    ) {
        if self.sdf_feather.is_none() {
            // 几何模式：`draw_shape` 会按 `sdf_feather = None` 路由到 geo 实例路径，
            // 不会再回到这里。
            self.line_chain(points, thickness, color);
            return;
        }
        // 退化输入**直接丢掉**，绝不能回落到 `line_chain`：那会经 `draw_shape`
        // 重新路由回 `instance_shape`（`sdf_feather` 仍是 `Some`），无限递归到栈溢出。
        // 旧写法把三个条件放在同一个 `if` 里，于是 `thickness == 0` / 点数 < 2 时递归。
        if points.len() < 2 || thickness == 0.0 {
            return;
        }
        if color.unwrap_or(self.color).a == 0.0 {
            return;
        }
        let closed = points.len() > 2
            && (points[0].0 - points[points.len() - 1].0).abs() < 0.001
            && (points[0].1 - points[points.len() - 1].1).abs() < 0.001;
        let vertex_count = if closed {
            points.len() - 1
        } else {
            points.len()
        };
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for &(x, y) in &points[..vertex_count] {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        let Some((start, count)) = self.intern_line_chain_edges(points) else {
            return;
        };
        let half = thickness * 0.5;
        let feather = self.sdf_feather.unwrap();
        if !self.push_sdf_instance(
            Pos::ZERO,
            [
                min_x - half - feather,
                min_y - half - feather,
                max_x + half + feather,
                max_y + half + feather,
            ],
            [min_x - half, min_y - half, max_x + half, max_y + half],
            [start as f32, count as f32, half, 0.0],
            7,
            [0.0, 0.0],
            color,
        ) {
            self.line_chain(points, thickness, color);
        }
    }

    /// 折线**逐点着色**（沿线渐变）的 SDF 实例。
    ///
    /// 语义：第 i 个点取 `colors[i]`，两点之间沿**弧长**线性过渡（片元逐像素求值）。
    /// 与 [`Self::instance_line_chain`] 共享同一份几何（边表/模板缓存按点集去重），
    /// 颜色走独立的**弧长色带表**：按实例下标寻址，所以同一份几何画两种颜色不会串。
    ///
    /// 降级（不 panic、不画错图）：
    /// - `colors.len() != points.len()` → 用 `colors[0]`（空则 `self.color`）单色画 + warn once；
    /// - `sdf_feather == None`（几何路径）→ 单色画 + warn once（geo/mesh 无逐点色）；
    /// - 全部 alpha 为 0 → 直接跳过。
    pub fn instance_line_chain_colors(
        &mut self,
        points: &[(f32, f32)],
        thickness: f32,
        colors: &[crate::color::Color],
    ) {
        let single = colors.first().copied().unwrap_or(self.color);
        if self.sdf_feather.is_none() {
            // 几何/geo 路径做不到逐点色：宁可单色也不要画成错的。
            warn_once(
                &RAMP_GEOM_WARNED,
                "vireo: draw_line_chain_colors 需要 SDF 路径（sdf_feather.is_some()）—— \
                 已按第一个颜色单色绘制",
            );
            self.line_chain(points, thickness, Some(single));
            return;
        }
        if points.len() < 2 || thickness == 0.0 || colors.len() != points.len() {
            if colors.len() != points.len() && !colors.is_empty() && points.len() >= 2 {
                warn_once(
                    &RAMP_LEN_WARNED,
                    "vireo: draw_line_chain_colors: colors.len() != points.len() —— \
                     已按第一个颜色单色绘制",
                );
            }
            self.instance_line_chain(points, thickness, Some(single));
            return;
        }
        if colors.iter().all(|c| c.a == 0.0) {
            return;
        }
        let closed = points.len() > 2
            && (points[0].0 - points[points.len() - 1].0).abs() < 0.001
            && (points[0].1 - points[points.len() - 1].1).abs() < 0.001;
        let vertex_count = if closed {
            points.len() - 1
        } else {
            points.len()
        };
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for &(x, y) in &points[..vertex_count] {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        let Some((start, count)) = self.intern_line_chain_edges(points) else {
            return;
        };
        let ramp = colors_to_ramp(points, colors);
        if ramp.is_empty() {
            self.instance_line_chain(points, thickness, Some(single));
            return;
        }
        let ramp_base = self.intern_ramp(&ramp);
        let half = thickness * 0.5;
        let feather = self.sdf_feather.unwrap();
        // 实例色传白色：片元会用色带**替换** `in.color`（贴图仍乘进去），
        // 同时绕开 `push_sdf_instance` 的 `color.a == 0` 早退。
        let before = self.instance_data.len();
        let pushed = self.push_sdf_instance(
            Pos::ZERO,
            [
                min_x - half - feather,
                min_y - half - feather,
                max_x + half + feather,
                max_y + half + feather,
            ],
            [min_x - half, min_y - half, max_x + half, max_y + half],
            [start as f32, count as f32, half, 0.0],
            7,
            [0.0, 0.0],
            Some(crate::color::colors::WHITE),
        );
        if !pushed {
            self.instance_line_chain(points, thickness, Some(single));
        }
        // `grad` = 色带基址 + 1（0 = 单色，见 `patch_instance_ramp_base`）。
        self.tag_last_instance_gradient(before, ramp_base);
    }

    /// 给"刚刚新增的那一个实例"打上渐变索引（`0` = 无渐变）。
    ///
    /// 只在恰好新增 1 个实例时生效：形状若走了几何/模板路径或提前 return，
    /// 这里什么都不做 —— 避免把渐变错打到别的实例上。
    fn tag_last_instance_gradient(&mut self, before_len: usize, ramp_base: u32) {
        if self.instance_data.len() != before_len + 1 {
            return;
        }
        if let Some(inst) = self.instance_data.last_mut() {
            inst.grad = ramp_base + 1;
        }
    }

    /// 用一条渐变绘制任意 [`Shape`](crate::shapes::Shape)。
    ///
    /// 渐变坐标由形状决定：线段沿 `p1 → p2`、折线沿弧长（此时 `grad.angle_deg` 被忽略）、
    /// 其余形状沿 `angle_deg` 并**跨满形状包围盒**。
    ///
    /// 渐变只存在于 SDF 实例路径：本方法会**强制**走 SDF 实例（`sdf_feather` 只决定边缘
    /// 软硬，`None` 等价于羽化 0 = 硬边）。1 个停点或全等色退化为普通单色绘制（逐像素一致）。
    pub fn shape_gradient(
        &mut self,
        shape: &crate::shapes::Shape<'_>,
        grad: crate::shapes::LinearGradient<'_>,
    ) {
        use crate::color::colors::WHITE;
        // 退化：没有有效停点 → 什么都不画；单色 → 按普通形状画（与老路径逐像素一致）。
        let kind = ramp_kind_for_shape(shape);
        let arc_scale = match shape {
            crate::shapes::Shape::LineChain { points, .. } => polyline_len(points),
            _ => 0.0,
        };
        let ramp = gradient_to_ramp(grad.stops, kind, grad.angle_deg, arc_scale);
        if ramp.is_empty() {
            let single = grad
                .stops
                .iter()
                .find(|s| s.color.a > 0.0 && s.color.r.is_finite())
                .map(|s| s.color);
            if let Some(c) = single {
                self.shape(shape, crate::shapes::ShapeOverride::new().color(c));
            }
            return;
        }
        let ramp_base = self.intern_ramp(&ramp);
        // 渐变只在 SDF 路径成立：pen state 是"几何"时按羽化 0（硬边）强制走 SDF。
        let saved_feather = self.sdf_feather;
        if saved_feather.is_none() {
            self.sdf_feather = Some(0.0);
        }
        let before = self.instance_data.len();
        self.shape(shape, crate::shapes::ShapeOverride::new().color(WHITE));
        self.sdf_feather = saved_feather;
        self.tag_last_instance_gradient(before, ramp_base);
    }

    /// 矩形线性渐变。见 [`crate::shapes::draw_rect_gradient`]。
    pub fn rect_gradient(
        &mut self,
        pos: Pos,
        w: f32,
        h: f32,
        grad: crate::shapes::LinearGradient<'_>,
    ) {
        self.shape_gradient(&crate::shapes::Shape::Rect { pos, w, h }, grad);
    }

    /// 圆角矩形线性渐变。见 [`crate::shapes::draw_rounded_rect_gradient`]。
    pub fn rounded_rect_gradient(
        &mut self,
        pos: Pos,
        w: f32,
        h: f32,
        radius: f32,
        grad: crate::shapes::LinearGradient<'_>,
    ) {
        self.shape_gradient(
            &crate::shapes::Shape::RoundedRect { pos, w, h, radius },
            grad,
        );
    }

    /// 圆的线性渐变（轴向跨越直径）。见 [`crate::shapes::draw_circle_gradient`]。
    pub fn circle_gradient(&mut self, pos: Pos, r: f32, grad: crate::shapes::LinearGradient<'_>) {
        self.shape_gradient(&crate::shapes::Shape::Circle { pos, r }, grad);
    }

    /// 线段渐变（沿 `p1 → p2`）。见 [`crate::shapes::draw_line_gradient`]。
    pub fn line_gradient(
        &mut self,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        thickness: f32,
        stops: &[crate::shapes::GradientStop],
    ) {
        self.shape_gradient(
            &crate::shapes::Shape::Line {
                x1,
                y1,
                x2,
                y2,
                thickness,
            },
            crate::shapes::LinearGradient::vertical(stops),
        );
    }

    /// 把编码好的色带登记进 [`Self::ramps`]（内容去重），返回 vec4 基址。
    fn intern_ramp(&mut self, ramp: &[f32]) -> u32 {
        let hash = ramp_hash(ramp);
        if let Some(candidates) = self.ramp_map.get(&hash) {
            for &base in candidates {
                let at = base as usize * 4;
                if let Some(existing) = self.ramps.get(at..at + ramp.len())
                    && existing == ramp
                {
                    return base;
                }
            }
        }
        let base = (self.ramps.len() / 4) as u32;
        self.ramps.extend_from_slice(ramp);
        self.ramp_map.entry(hash).or_default().push(base);
        base
    }

    /// Add an instanced rectangle outline.
    pub fn instance_rect_outline(
        &mut self,
        pos: Pos,
        w: f32,
        h: f32,
        thickness: f32,
        color: Option<crate::color::Color>,
    ) {
        let half = thickness * 0.5;
        let points = [
            (half, half),
            (w - half, half),
            (w - half, h - half),
            (half, h - half),
            (half, half),
        ];
        let saved = self.transform;
        self.transform = Some(match saved {
            Some(transform) => transform.then(&Transform::translation(pos.x, pos.y)),
            None => Transform::translation(pos.x, pos.y),
        });
        self.invalidate_transform_cache();
        self.instance_line_chain(&points, thickness, color);
        self.transform = saved;
        self.invalidate_transform_cache();
    }

    /// Add an instanced circle outline.
    pub fn instance_circle_outline(
        &mut self,
        pos: Pos,
        r: f32,
        thickness: f32,
        color: Option<crate::color::Color>,
        segments: u32,
    ) {
        let n = segments.max(8) as usize;
        let mut points = Vec::with_capacity(n + 1);
        for i in 0..n {
            let angle = std::f32::consts::TAU * i as f32 / n as f32;
            points.push((r * angle.cos(), r * angle.sin()));
        }
        points.push(points[0]);
        let saved = self.transform;
        self.transform = Some(match saved {
            Some(transform) => transform.then(&Transform::translation(pos.x, pos.y)),
            None => Transform::translation(pos.x, pos.y),
        });
        self.invalidate_transform_cache();
        self.instance_line_chain(&points, thickness, color);
        self.transform = saved;
        self.invalidate_transform_cache();
    }

    /// Add an instanced ellipse outline.
    pub fn instance_ellipse_outline(
        &mut self,
        pos: Pos,
        rx: f32,
        ry: f32,
        thickness: f32,
        color: Option<crate::color::Color>,
        segments: u32,
    ) {
        let n = segments.max(16) as usize;
        let mut points = Vec::with_capacity(n + 1);
        for i in 0..n {
            let angle = std::f32::consts::TAU * i as f32 / n as f32;
            points.push((rx * angle.cos(), ry * angle.sin()));
        }
        points.push(points[0]);
        let saved = self.transform;
        self.transform = Some(match saved {
            Some(transform) => transform.then(&Transform::translation(pos.x, pos.y)),
            None => Transform::translation(pos.x, pos.y),
        });
        self.invalidate_transform_cache();
        self.instance_line_chain(&points, thickness, color);
        self.transform = saved;
        self.invalidate_transform_cache();
    }

    /// Add an instanced triangle outline.
    pub fn instance_triangle_outline(
        &mut self,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        x3: f32,
        y3: f32,
        thickness: f32,
        color: Option<crate::color::Color>,
    ) {
        self.instance_line_chain(&[(x1, y1), (x2, y2), (x3, y3), (x1, y1)], thickness, color);
    }

    /// Add an instanced polygon outline.
    pub fn instance_polygon_outline(
        &mut self,
        points: &[(f32, f32)],
        thickness: f32,
        color: Option<crate::color::Color>,
    ) {
        if points.len() < 3 {
            return;
        }
        let mut closed = Vec::with_capacity(points.len() + 1);
        closed.extend_from_slice(points);
        closed.push(points[0]);
        self.instance_line_chain(&closed, thickness, color);
    }

    /// Add an instanced rounded rectangle outline.
    pub fn instance_rounded_rect_outline(
        &mut self,
        pos: Pos,
        w: f32,
        h: f32,
        radius: f32,
        thickness: f32,
        color: Option<crate::color::Color>,
        corner_segments: u32,
    ) {
        let r = radius.min(w * 0.5).min(h * 0.5);
        if r <= 0.0 {
            self.instance_rect_outline(pos, w, h, thickness, color);
            return;
        }
        let half = thickness * 0.5;
        let inner_radius = (r - half).max(0.0);
        let segments = corner_segments.max(2);
        let mut points = Vec::with_capacity((segments as usize + 1) * 4 + 1);
        for (cx, cy, start, end) in [
            (r, r, std::f32::consts::PI, std::f32::consts::PI * 1.5),
            (w - r, r, std::f32::consts::PI * 1.5, std::f32::consts::TAU),
            (w - r, h - r, 0.0, std::f32::consts::FRAC_PI_2),
            (r, h - r, std::f32::consts::FRAC_PI_2, std::f32::consts::PI),
        ] {
            if inner_radius > 0.0 {
                for i in 0..=segments {
                    let angle = start + (end - start) * i as f32 / segments as f32;
                    points.push((
                        cx + inner_radius * angle.cos(),
                        cy + inner_radius * angle.sin(),
                    ));
                }
            } else {
                points.push((cx, cy));
            }
        }
        points.push(points[0]);
        let saved = self.transform;
        self.transform = Some(match saved {
            Some(transform) => transform.then(&Transform::translation(pos.x, pos.y)),
            None => Transform::translation(pos.x, pos.y),
        });
        self.invalidate_transform_cache();
        self.instance_line_chain(&points, thickness, color);
        self.transform = saved;
        self.invalidate_transform_cache();
    }

    /// Add an instanced arc outline.
    pub fn instance_sector_outline(
        &mut self,
        pos: Pos,
        r: f32,
        start_angle: f32,
        end_angle: f32,
        thickness: f32,
        color: Option<crate::color::Color>,
        segments: u32,
    ) {
        let n = segments.max(2);
        let mut points = Vec::with_capacity(n as usize + 3);
        points.push((0.0, 0.0));
        for i in 0..=n {
            let angle = start_angle + (end_angle - start_angle) * i as f32 / n as f32;
            points.push((r * angle.cos(), r * angle.sin()));
        }
        points.push((0.0, 0.0));
        let saved = self.transform;
        self.transform = Some(match saved {
            Some(transform) => transform.then(&Transform::translation(pos.x, pos.y)),
            None => Transform::translation(pos.x, pos.y),
        });
        self.invalidate_transform_cache();
        self.instance_line_chain(&points, thickness, color);
        self.transform = saved;
        self.invalidate_transform_cache();
    }

    /// 弧线描边（只有弧，不含两条半径）：沿弧采样折线交给 [`Self::instance_line_chain`]。
    ///
    /// 与 [`Self::instance_sector_outline`] 同一套实现，只是不加圆心与半径两点。
    pub fn instance_arc(
        &mut self,
        pos: Pos,
        r: f32,
        start_angle: f32,
        end_angle: f32,
        thickness: f32,
        color: Option<crate::color::Color>,
        segments: u32,
    ) {
        if !r.is_finite()
            || !thickness.is_finite()
            || !start_angle.is_finite()
            || !end_angle.is_finite()
            || r <= 0.0
            || thickness <= 0.0
        {
            return;
        }
        let span = end_angle - start_angle;
        if span.abs() * r < 1e-4 {
            return;
        }
        let n = segments.max(2);
        let mut points = Vec::with_capacity(n as usize + 1);
        for i in 0..=n {
            let angle = start_angle + (end_angle - start_angle) * i as f32 / n as f32;
            points.push((r * angle.cos(), r * angle.sin()));
        }
        let saved = self.transform;
        self.transform = Some(match saved {
            Some(transform) => transform.then(&Transform::translation(pos.x, pos.y)),
            None => Transform::translation(pos.x, pos.y),
        });
        self.invalidate_transform_cache();
        self.instance_line_chain(&points, thickness, color);
        self.transform = saved;
        self.invalidate_transform_cache();
    }

    /// Draw any [`crate::shapes::Shape`] through the instanced SDF path.
    ///
    /// This mirrors [`crate::shapes::draw_shape`]. In geometry mode
    /// (`sdf_feather = None`) individual calls fall back to the ordinary mesh path.
    pub fn instance_shape(
        &mut self,
        shape: &crate::shapes::Shape<'_>,
        opts: crate::shapes::ShapeOverride,
    ) {
        self.record_pending_mesh_command();
        let saved_color = self.color;
        let saved_feather = self.sdf_feather;
        let saved_uv = self.uv;
        let saved_transform = self.transform;
        let saved_cache = self.cached_transform_index;
        let saved_bg = self.bind_group.clone();
        if let Some(color) = opts.color {
            self.color = color;
        }
        if let Some(feather) = opts.sdf_feather {
            self.sdf_feather = feather;
        }
        if let Some(uv) = opts.uv {
            self.uv = uv;
        }

        let shape_pos = shape.position();
        let base = shape_pos.map_or(Transform::IDENTITY, |p| Transform::translation(p.x, p.y));
        if shape_pos.is_some() || opts.transform.is_some() {
            let current = self.transform.take();
            self.transform = Some(match (current, opts.transform) {
                (Some(existing), Some(transform)) => existing.then(&base).then(&transform),
                (Some(existing), None) => existing.then(&base),
                (None, Some(transform)) => base.then(&transform),
                (None, None) => base,
            });
            self.invalidate_transform_cache();
        }
        let texture_overridden = opts.bind_group.is_some();
        if let Some(bind_group) = opts.bind_group {
            self.add_texture_segment(self.bind_group.clone());
            self.add_instance_texture_segment(self.bind_group.clone());
            self.add_particle_texture_segment(self.bind_group.clone());
            self.advance_shape_texture_generation();
            self.bind_group = bind_group;
        }

        let color = Some(self.color);
        match shape {
            crate::shapes::Shape::Rect { w, h, .. } => {
                self.instance_rectangle(Pos::ZERO, *w, *h, color)
            }
            crate::shapes::Shape::RoundedRect { w, h, radius, .. } => {
                self.instance_rounded_rect(Pos::ZERO, *w, *h, *radius, color)
            }
            crate::shapes::Shape::Circle { r, .. } => self.instance_circle(Pos::ZERO, *r, color),
            crate::shapes::Shape::Ellipse { rx, ry, .. } => {
                self.instance_ellipse(Pos::ZERO, *rx, *ry, color)
            }
            crate::shapes::Shape::Line {
                x1,
                y1,
                x2,
                y2,
                thickness,
            } => self.instance_line(*x1, *y1, *x2, *y2, *thickness, color),
            crate::shapes::Shape::LineChain { points, thickness } => {
                self.instance_line_chain(points, *thickness, color)
            }
            crate::shapes::Shape::Triangle {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => self.instance_triangle(*x1, *y1, *x2, *y2, *x3, *y3, color),
            crate::shapes::Shape::Polygon { points } => self.instance_polygon(points, color),
            crate::shapes::Shape::Sector { r, start, end, .. } => {
                self.instance_sector(Pos::ZERO, *r, *start, *end, color)
            }
            crate::shapes::Shape::RectOutline {
                w, h, thickness, ..
            } => self.instance_rect_outline(Pos::ZERO, *w, *h, *thickness, color),
            crate::shapes::Shape::CircleOutline {
                r,
                thickness,
                segments,
                ..
            } => self.instance_circle_outline(Pos::ZERO, *r, *thickness, color, *segments),
            crate::shapes::Shape::EllipseOutline {
                rx,
                ry,
                thickness,
                segments,
                ..
            } => self.instance_ellipse_outline(Pos::ZERO, *rx, *ry, *thickness, color, *segments),
            crate::shapes::Shape::RoundedRectOutline {
                w,
                h,
                radius,
                thickness,
                corner_segments,
                ..
            } => self.instance_rounded_rect_outline(
                Pos::ZERO,
                *w,
                *h,
                *radius,
                *thickness,
                color,
                *corner_segments,
            ),
            crate::shapes::Shape::TriangleOutline {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
                thickness,
            } => self.instance_triangle_outline(*x1, *y1, *x2, *y2, *x3, *y3, *thickness, color),
            crate::shapes::Shape::PolygonOutline { points, thickness } => {
                self.instance_polygon_outline(points, *thickness, color)
            }
            crate::shapes::Shape::SectorOutline {
                r,
                start,
                end,
                thickness,
                segments,
                ..
            } => self.instance_sector_outline(
                Pos::ZERO,
                *r,
                *start,
                *end,
                *thickness,
                color,
                *segments,
            ),
            crate::shapes::Shape::Arc {
                r,
                start,
                end,
                thickness,
                segments,
                ..
            } => self.instance_arc(Pos::ZERO, *r, *start, *end, *thickness, color, *segments),
        }

        if texture_overridden {
            self.add_texture_segment(self.bind_group.clone());
            self.add_instance_texture_segment(self.bind_group.clone());
            self.add_particle_texture_segment(self.bind_group.clone());
            self.advance_shape_texture_generation();
        }
        self.bind_group = saved_bg;
        self.transform = saved_transform;
        self.cached_transform_index = saved_cache;
        self.uv = saved_uv;
        self.sdf_feather = saved_feather;
        self.color = saved_color;
    }

    /// 几何模板实例化路径（`draw_shape` 几何模式热路径）。
    ///
    /// 与 [`Self::instance_shape`]（SDF 实例路径）平行的几何版本：位置进 transform，
    /// 几何本体（模板）只生成一次并复用，实例只携带 color/transform。
    /// 纹理/材质处理语义与 instance_shape 一致。
    pub(crate) fn geo_instance_shape(
        &mut self,
        shape: &crate::shapes::Shape<'_>,
        opts: crate::shapes::ShapeOverride,
    ) {
        self.record_pending_mesh_command();
        // custom VS 必须按几何实例契约读取；不支持该布局时跳过形状（不回落 mesh）。
        if let Some(material) = self.custom_material.as_ref() {
            if material.has_custom_vertex_shader()
                && !material.supports_shape_layout(ShapeVertexLayout::GeoInstance)
            {
                material.warn_unsupported_once(ShapeVertexLayout::GeoInstance);
                return;
            }
        }
        let saved_color = self.color;
        let saved_feather = self.sdf_feather;
        let saved_uv = self.uv;
        let saved_transform = self.transform;
        let saved_cache = self.cached_transform_index;
        // 仅覆盖时才存恢复（`bind_group` 是 Arc：无条件 clone＋写回＝每 rect
        // 两次原子涨落，值却不变；密集墙每帧上万次，省掉零行为变化）。
        let saved_bg = opts.bind_group.as_ref().map(|_| self.bind_group.clone());
        if let Some(color) = opts.color {
            self.color = color;
        }
        if let Some(feather) = opts.sdf_feather {
            self.sdf_feather = feather;
        }
        if let Some(uv) = opts.uv {
            self.uv = uv;
        }

        let shape_pos = shape.position();
        let base = shape_pos.map_or(Transform::IDENTITY, |p| Transform::translation(p.x, p.y));
        if shape_pos.is_some() || opts.transform.is_some() {
            let current = self.transform.take();
            self.transform = Some(match (current, opts.transform) {
                (Some(existing), Some(transform)) => existing.then(&base).then(&transform),
                (Some(existing), None) => existing.then(&base),
                (None, Some(transform)) => base.then(&transform),
                (None, None) => base,
            });
            self.invalidate_transform_cache();
        }
        let texture_overridden = opts.bind_group.is_some();
        if let Some(bind_group) = opts.bind_group {
            self.add_texture_segment(self.bind_group.clone());
            self.add_geo_instance_texture_segment(self.bind_group.clone());
            self.advance_shape_texture_generation();
            self.bind_group = bind_group;
        }

        let color = self.color;
        match shape {
            crate::shapes::Shape::Rect { w, h, .. } => {
                crate::shapes::geo_emit_rectangle(self, *w, *h, color)
            }
            crate::shapes::Shape::RoundedRect { w, h, radius, .. } => {
                crate::shapes::geo_emit_rounded_rect(self, *w, *h, *radius, color)
            }
            crate::shapes::Shape::Circle { r, .. } => {
                crate::shapes::geo_emit_circle(self, *r, color)
            }
            crate::shapes::Shape::Ellipse { rx, ry, .. } => {
                crate::shapes::geo_emit_ellipse(self, *rx, *ry, color)
            }
            crate::shapes::Shape::Line {
                x1,
                y1,
                x2,
                y2,
                thickness,
            } => crate::shapes::geo_emit_line(self, *x1, *y1, *x2, *y2, *thickness, color),
            crate::shapes::Shape::LineChain { points, thickness } => {
                crate::shapes::geo_emit_line_chain(self, points, *thickness, color)
            }
            crate::shapes::Shape::Triangle {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => crate::shapes::geo_emit_triangle(self, *x1, *y1, *x2, *y2, *x3, *y3, color),
            crate::shapes::Shape::Polygon { points } => {
                crate::shapes::geo_emit_polygon(self, points, color)
            }
            crate::shapes::Shape::Sector { r, start, end, .. } => {
                crate::shapes::geo_emit_sector(self, *r, *start, *end, color)
            }
            crate::shapes::Shape::RectOutline {
                w, h, thickness, ..
            } => crate::shapes::geo_emit_rect_outline(self, *w, *h, *thickness, color),
            crate::shapes::Shape::CircleOutline {
                r,
                thickness,
                segments,
                ..
            } => crate::shapes::geo_emit_circle_outline(self, *r, *thickness, color, *segments),
            crate::shapes::Shape::EllipseOutline {
                rx,
                ry,
                thickness,
                segments,
                ..
            } => crate::shapes::geo_emit_ellipse_outline(
                self, *rx, *ry, *thickness, color, *segments,
            ),
            crate::shapes::Shape::RoundedRectOutline {
                w,
                h,
                radius,
                thickness,
                corner_segments,
                ..
            } => crate::shapes::geo_emit_rounded_rect_outline(
                self,
                *w,
                *h,
                *radius,
                *thickness,
                color,
                *corner_segments,
            ),
            crate::shapes::Shape::TriangleOutline {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
                thickness,
            } => crate::shapes::geo_emit_triangle_outline(
                self, *x1, *y1, *x2, *y2, *x3, *y3, *thickness, color,
            ),
            crate::shapes::Shape::PolygonOutline { points, thickness } => {
                crate::shapes::geo_emit_polygon_outline(self, points, *thickness, color)
            }
            crate::shapes::Shape::SectorOutline {
                r,
                start,
                end,
                thickness,
                segments,
                ..
            } => crate::shapes::geo_emit_sector_outline(
                self, *r, *start, *end, *thickness, color, *segments,
            ),
            crate::shapes::Shape::Arc {
                r,
                start,
                end,
                thickness,
                segments,
                ..
            } => crate::shapes::geo_emit_arc(self, *r, *start, *end, *thickness, color, *segments),
        }

        if texture_overridden {
            self.add_texture_segment(self.bind_group.clone());
            self.add_geo_instance_texture_segment(self.bind_group.clone());
            self.advance_shape_texture_generation();
            self.bind_group = saved_bg.unwrap_or(None);
        }
        self.transform = saved_transform;
        self.cached_transform_index = saved_cache;
        self.uv = saved_uv;
        self.sdf_feather = saved_feather;
        self.color = saved_color;
    }

    // ---- 形状委托（去 draw_ 前缀） ----

    pub fn rectangle(&mut self, pos: Pos, w: f32, h: f32, c: Option<crate::color::Color>) {
        crate::shapes::draw_rectangle(self, pos, w, h, c);
    }
    pub fn circle(&mut self, pos: Pos, r: f32, c: Option<crate::color::Color>) {
        crate::shapes::draw_circle(self, pos, r, c);
    }
    pub fn line(
        &mut self,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        t: f32,
        c: Option<crate::color::Color>,
    ) {
        crate::shapes::draw_line(self, x1, y1, x2, y2, t, c);
    }
    pub fn ellipse(&mut self, pos: Pos, rx: f32, ry: f32, c: Option<crate::color::Color>) {
        crate::shapes::draw_ellipse(self, pos, rx, ry, c);
    }
    pub fn rounded_rect(
        &mut self,
        pos: Pos,
        w: f32,
        h: f32,
        r: f32,
        c: Option<crate::color::Color>,
    ) {
        crate::shapes::draw_rounded_rect(self, pos, w, h, r, c);
    }
    pub fn triangle(
        &mut self,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        x3: f32,
        y3: f32,
        c: Option<crate::color::Color>,
    ) {
        crate::shapes::draw_triangle(self, x1, y1, x2, y2, x3, y3, c);
    }
    pub fn polygon(&mut self, pts: &[(f32, f32)], c: Option<crate::color::Color>) {
        crate::shapes::draw_polygon(self, pts, c);
    }
    pub fn sector(&mut self, pos: Pos, r: f32, sa: f32, ea: f32, c: Option<crate::color::Color>) {
        crate::shapes::draw_sector(self, pos, r, sa, ea, c);
    }
    pub fn rect_outline(
        &mut self,
        pos: Pos,
        w: f32,
        h: f32,
        t: f32,
        c: Option<crate::color::Color>,
    ) {
        crate::shapes::draw_rect_outline(self, pos, w, h, t, c);
    }
    pub fn circle_outline(
        &mut self,
        pos: Pos,
        r: f32,
        t: f32,
        c: Option<crate::color::Color>,
        seg: u32,
    ) {
        crate::shapes::draw_circle_outline(self, pos, r, t, c, seg);
    }
    pub fn ellipse_outline(
        &mut self,
        pos: Pos,
        rx: f32,
        ry: f32,
        t: f32,
        c: Option<crate::color::Color>,
        seg: u32,
    ) {
        crate::shapes::draw_ellipse_outline(self, pos, rx, ry, t, c, seg);
    }
    pub fn rounded_rect_outline(
        &mut self,
        pos: Pos,
        w: f32,
        h: f32,
        r: f32,
        t: f32,
        c: Option<crate::color::Color>,
        cs: u32,
    ) {
        crate::shapes::draw_rounded_rect_outline(self, pos, w, h, r, t, c, cs);
    }
    pub fn line_chain(&mut self, pts: &[(f32, f32)], t: f32, c: Option<crate::color::Color>) {
        crate::shapes::draw_line_chain(self, pts, t, c);
    }
    /// 折线沿线渐变（逐点色）。语义见 [`crate::shapes::draw_line_chain_colors`]。
    pub fn line_chain_colors(&mut self, pts: &[(f32, f32)], t: f32, c: &[crate::color::Color]) {
        crate::shapes::draw_line_chain_colors(self, pts, t, c);
    }
    pub fn triangle_outline(
        &mut self,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        x3: f32,
        y3: f32,
        t: f32,
        c: Option<crate::color::Color>,
    ) {
        crate::shapes::draw_triangle_outline(self, x1, y1, x2, y2, x3, y3, t, c);
    }
    pub fn polygon_outline(&mut self, pts: &[(f32, f32)], t: f32, c: Option<crate::color::Color>) {
        crate::shapes::draw_polygon_outline(self, pts, t, c);
    }
    pub fn sector_outline(
        &mut self,
        pos: Pos,
        r: f32,
        sa: f32,
        ea: f32,
        t: f32,
        c: Option<crate::color::Color>,
        seg: u32,
    ) {
        crate::shapes::draw_sector_outline(self, pos, r, sa, ea, t, c, seg);
    }
    /// 弧线描边（只有弧，不含两条半径）。语义见 [`crate::shapes::draw_arc`]。
    pub fn arc(
        &mut self,
        pos: Pos,
        r: f32,
        sa: f32,
        ea: f32,
        t: f32,
        c: Option<crate::color::Color>,
        seg: u32,
    ) {
        crate::shapes::draw_arc(self, pos, r, sa, ea, t, c, seg);
    }
    pub fn shape(&mut self, shape: &crate::shapes::Shape<'_>, opts: crate::shapes::ShapeOverride) {
        crate::shapes::draw_shape(self, shape, opts);
    }

    /// 添加文字，自动捕获当前 transform。
    pub fn text(&mut self, text: &str, pos: Pos, def: TextDef, ov: crate::text::TextOverride) {
        let idx = self.current_transform_index();
        self.texts.push_indexed(text, pos, def, ov, idx);
    }

    /// 使用 [`crate::text::StableText`] 直接绘制（位置 pos + 覆盖 ov；字号等已在创建时定型）。
    pub fn text_stable(
        &mut self,
        stable: &crate::text::StableText,
        pos: Pos,
        ov: crate::text::TextOverride,
    ) {
        let idx = self.current_transform_index();
        self.texts.push_stable_indexed(stable, pos, ov, idx);
    }

    /// HUD 多段（Normal / Dynamic / Glyphs / Stable），捕获当前 transform。
    pub fn text_parts(
        &mut self,
        parts: &[crate::text::TextPart],
        pos: Pos,
        def: TextDef,
        ov: crate::text::TextOverride,
    ) {
        let idx = self.current_transform_index();
        self.texts.push_parts_indexed(parts, pos, def, ov, idx);
    }

    /// HUD 自动切分（[`crate::text::split_hud`]），捕获当前 transform。
    pub fn text_hud(&mut self, text: &str, pos: Pos, def: TextDef, ov: crate::text::TextOverride) {
        let idx = self.current_transform_index();
        self.texts.push_hud_indexed(text, pos, def, ov, idx);
    }

    /// 绘制 [`crate::text::HudLine`]，捕获当前 transform。
    pub fn hud_line(
        &mut self,
        line: &crate::text::HudLine,
        pos: Pos,
        def: TextDef,
        ov: crate::text::TextOverride,
    ) {
        let idx = self.current_transform_index();
        line.draw_indexed(&mut self.texts, pos, def, ov, idx);
    }
}

#[cfg(test)]
mod ramp_tests {
    use super::{
        RAMP_EPS, RAMP_KIND_ARC, RAMP_KIND_AXIAL, RAMP_KIND_SEGMENT, RAMP_MAX_STOPS,
        colors_to_ramp, encode_ramp, gradient_to_ramp, point_colors_to_stops, premul,
        simplify_premul_stops,
    };
    use crate::color::Color;
    use crate::math::Pos;
    use crate::shapes::LinearGradient;

    fn white(a: f32) -> Color {
        Color::new(1.0, 1.0, 1.0, a)
    }

    /// 解出新布局：`header(count, kind)` + `axis(cos,sin)` + 每 stop `(at)`+`(rgba)`。
    /// 返回值里的第二项是 `kind`（旧布局这里是 `total_arc`）。
    fn decode(ramp: &[f32]) -> (usize, f32, Vec<(f32, [f32; 4])>) {
        let count = ramp[0] as usize;
        let kind = ramp[1];
        let mut stops = Vec::with_capacity(count);
        for k in 0..count {
            let at = ramp[(2 + 2 * k) * 4];
            let c = [
                ramp[(3 + 2 * k) * 4],
                ramp[(3 + 2 * k) * 4 + 1],
                ramp[(3 + 2 * k) * 4 + 2],
                ramp[(3 + 2 * k) * 4 + 3],
            ];
            stops.push((at, c));
        }
        (count, kind, stops)
    }

    // ---- 逐点色 → 弧长 stop ----

    /// `at` 必须是**绝对**弧长、单调、首尾精确；片元直接拿它比较，错一点就是错色。
    #[test]
    fn stops_use_absolute_arc_length() {
        let pts = [(0.0, 0.0), (10.0, 0.0), (10.0, 20.0)];
        let colors = [white(1.0), white(0.5), white(0.0)];
        let stops = point_colors_to_stops(&pts, &colors);
        assert_eq!(stops.len(), 3);
        assert_eq!(stops[0].0, 0.0);
        assert_eq!(stops[1].0, 10.0);
        assert_eq!(stops[2].0, 30.0);
        assert_eq!(stops[2].1.a, 0.0, "末点色必须精确落地");
    }

    /// 退化段（重合点）必须与边表**同一判定**跳过，且不因此错位后面的颜色。
    #[test]
    fn degenerate_segments_are_skipped_like_edges() {
        let pts = [(0.0, 0.0), (0.0, 0.0), (0.0, 10.0)];
        let colors = [white(1.0), white(0.9), white(0.2)];
        let stops = point_colors_to_stops(&pts, &colors);
        assert_eq!(stops.len(), 2, "重合点不产生 stop");
        assert_eq!(stops[1].0, 10.0);
        assert_eq!(stops[1].1.a, 0.2, "有效段终点的颜色必须是它自己的");
    }

    /// 闭合链：末点即首点，wrap 段终点用 colors[0]。
    #[test]
    fn closed_chain_wraps_back_to_first_color() {
        let pts = [(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 0.0)];
        let colors = [white(1.0), white(0.6), white(0.3), white(1.0)];
        let stops = point_colors_to_stops(&pts, &colors);
        assert_eq!(stops.len(), 4, "3 个顶点 + wrap 终点");
        let last = stops.last().unwrap();
        assert_eq!(last.1.a, 1.0, "wrap 段回到首色");
        // 周长 = (0,0)→(10,0) 10 + (10,0)→(10,10) 10 + (10,10)→(0,0) √200
        assert!(
            (last.0 - (20.0 + 200f32.sqrt())).abs() < 1e-3,
            "at = {}",
            last.0
        );
    }

    /// 全部点重合：也要给出 2 个 stop，别让着色器读到 count=1。
    #[test]
    fn all_coincident_points_still_emit_two_stops() {
        let pts = [(5.0, 5.0), (5.0, 5.0), (5.0, 5.0)];
        let colors = [white(1.0), white(0.5), white(0.0)];
        let stops = point_colors_to_stops(&pts, &colors);
        assert_eq!(stops.len(), 2);
    }

    // ---- DP 简化 ----

    /// 线性 ramp 200 点必须塌成 2 个 stop —— 这是"别把 200 个 stop 塞进片元循环"的保证。
    #[test]
    fn linear_ramp_simplifies_to_two_stops() {
        let pts: Vec<(f32, f32)> = (0..200).map(|i| (i as f32, 0.0)).collect();
        let colors: Vec<Color> = (0..200)
            .map(|i| white(0.8 - 0.8 * i as f32 / 199.0))
            .collect();
        let ramp = colors_to_ramp(&pts, &colors);
        let (count, _kind, stops) = decode(&ramp);
        assert_eq!(count, 2, "线性 ramp 不该留 200 个 stop");
        assert!((stops[1].0 - 199.0).abs() < 1e-2, "末个 at 应等于总弧长");
        assert!((stops[0].1[3] - 0.8).abs() < 1e-6, "起点 alpha");
        assert!(stops[1].1[3].abs() < 1e-3, "终点 alpha");
    }

    /// "常量 + 淡出 + 常量"（vault 的形态）必须保留住平台段。
    #[test]
    fn constant_then_fade_keeps_plateau() {
        let mut pts = Vec::new();
        let mut colors = Vec::new();
        for i in 0..60 {
            pts.push((i as f32, 0.0));
            // 0..30：常量 0.8；30..50：线性到 0；50..60：0
            let a = if i <= 30 {
                0.8
            } else if i <= 50 {
                0.8 * (1.0 - (i - 30) as f32 / 20.0)
            } else {
                0.0
            };
            colors.push(white(a));
        }
        let ramp = colors_to_ramp(&pts, &colors);
        let (count, _, stops) = decode(&ramp);
        assert!(count <= 6, "应压到 ≤6 个 stop，实际 {count}");
        // 平台段：至少有两个相邻 stop 的 alpha 都是 0.8
        let plateau = stops
            .windows(2)
            .any(|w| (w[0].1[3] - 0.8).abs() < 1e-6 && (w[1].1[3] - 0.8).abs() < 1e-6);
        assert!(plateau, "常量段不能被简化掉");
    }

    /// 简化误差必须**真的有上界**：随机折线，逐点比对重建值。
    #[test]
    fn simplification_error_is_bounded() {
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 40) as f32 / f32::from_bits(0x4b80_0000) // ~ [0, 2)
        };
        for _ in 0..200 {
            let n = 8 + (next() as usize % 40);
            let mut stops: Vec<(f32, [f32; 4])> = Vec::with_capacity(n);
            for k in 0..n {
                let at = k as f32 * 1.7;
                let a = (next() * 0.5).clamp(0.0, 1.0);
                stops.push((at, [a, a * 0.5, a * 0.25, a]));
            }
            let simplified = simplify_premul_stops(&stops, RAMP_EPS);
            // 逐点用简化后的折线重建，误差必须 ≤ eps（加上浮点余量）
            for &(at, c) in &stops {
                let mut i = 0;
                while i + 1 < simplified.len() && simplified[i + 1].0 < at {
                    i += 1;
                }
                let (a0, c0) = simplified[i];
                let (a1, c1) = simplified[(i + 1).min(simplified.len() - 1)];
                let t = if (a1 - a0).abs() < 1e-6 {
                    0.0
                } else {
                    ((at - a0) / (a1 - a0)).clamp(0.0, 1.0)
                };
                for ch in 0..4 {
                    let got = c0[ch] + (c1[ch] - c0[ch]) * t;
                    let err = (got - c[ch]).abs();
                    assert!(
                        err <= RAMP_EPS + 1e-4,
                        "通道 {ch} 误差 {err} 超过 {RAMP_EPS}"
                    );
                }
            }
        }
    }

    /// stop 上限：每个点一种色也要被压到 `RAMP_MAX_STOPS` 以内（片元循环有界）。
    #[test]
    fn stop_count_is_capped() {
        let n = 500;
        let pts: Vec<(f32, f32)> = (0..n).map(|i| (i as f32, 0.0)).collect();
        let colors: Vec<Color> = (0..n)
            .map(|i| Color::new(i as f32 / n as f32, 0.3, 0.7, 0.5))
            .collect();
        let ramp = colors_to_ramp(&pts, &colors);
        let (count, _, _) = decode(&ramp);
        assert!(count <= RAMP_MAX_STOPS, "count={count} 超上限");
        assert!(count >= 2);
    }

    // ---- 编码 / 去重 ----

    /// 内容相同的色带必须复用同一个基址（否则静态 UI 每帧都在长 buffer）。
    #[test]
    fn identical_ramps_dedupe() {
        let mut batch = super::DrawBatch::new();
        let a = colors_to_ramp(&[(0.0, 0.0), (10.0, 0.0)], &[white(1.0), white(0.0)]);
        let b = a.clone();
        let base_a = batch.intern_ramp(&a);
        let base_b = batch.intern_ramp(&b);
        assert_eq!(base_a, base_b, "同内容必须共用一份");
        assert_eq!(batch.ramps.len(), a.len(), "不该重复追加");
    }

    /// 差 1/255 就是不同色带 —— 去重不能靠"看起来差不多"。
    #[test]
    fn near_identical_ramps_are_distinct() {
        let mut batch = super::DrawBatch::new();
        let a = colors_to_ramp(&[(0.0, 0.0), (10.0, 0.0)], &[white(1.0), white(0.0)]);
        let b = colors_to_ramp(
            &[(0.0, 0.0), (10.0, 0.0)],
            &[white(1.0), white(1.0 / 255.0)],
        );
        let base_a = batch.intern_ramp(&a);
        let base_b = batch.intern_ramp(&b);
        assert_ne!(base_a, base_b);
    }

    /// 编码布局必须与着色器的公式一致：
    /// `header(count, kind)` + `axis(cos, sin)` + 每 stop `(at)` + `(rgba 预乘)`。
    #[test]
    fn encoding_layout_and_premultiplication() {
        let stops = vec![(0.0f32, premul(white(0.5))), (10.0, premul(white(0.0)))];
        let ramp = encode_ramp(&stops, RAMP_KIND_ARC, 0.0);
        // 头 2 个 vec4 + 每 stop 2 个 vec4
        assert_eq!(ramp.len(), (2 + 2 * 2) * 4);
        assert_eq!(ramp[0], 2.0, "header.count");
        assert_eq!(ramp[1], RAMP_KIND_ARC, "header.kind");
        assert_eq!(ramp[8], 0.0, "stop0.at");
        assert_eq!(ramp[12], 0.5, "stop0 预乘 r = r*a");
        assert_eq!(ramp[15], 0.5, "stop0 a");
    }

    /// 轴向编码：方向 = `(sinθ, cosθ)`（0° ⇒ 自上而下），kind = 0。
    #[test]
    fn axial_encoding_stores_direction() {
        let stops = vec![(0.0f32, premul(white(1.0))), (1.0, premul(white(0.0)))];
        // 0° → (0, 1)：竖直向下
        let v = encode_ramp(&stops, RAMP_KIND_AXIAL, 0.0);
        assert_eq!(v[1], RAMP_KIND_AXIAL);
        assert!(v[4].abs() < 1e-6, "sin(0°) ≈ 0，实际 {}", v[4]);
        assert!((v[5] - 1.0).abs() < 1e-6, "cos(0°) ≈ 1，实际 {}", v[5]);
        // 90° → (1, 0)：水平向右
        let h = encode_ramp(&stops, RAMP_KIND_AXIAL, std::f32::consts::FRAC_PI_2);
        assert!((h[4] - 1.0).abs() < 1e-6, "sin(90°) ≈ 1，实际 {}", h[4]);
        assert!(h[5].abs() < 1e-6, "cos(90°) ≈ 0，实际 {}", h[5]);
    }
    // ---- 渐变停点编码（kind 0 / 2） ----

    fn gs(at: f32, a: f32) -> crate::shapes::GradientStop {
        crate::shapes::GradientStop::new(at, white(a))
    }

    /// 乱序输入必须按 `at` 排序，颜色按预乘写进表里。
    #[test]
    fn gradient_stops_sorted_and_premultiplied() {
        let stops = [gs(1.0, 0.0), gs(0.0, 1.0)];
        let ramp = gradient_to_ramp(&stops, RAMP_KIND_AXIAL, 0.0, 0.0);
        let (count, kind, decoded) = decode(&ramp);
        assert_eq!(count, 2);
        assert_eq!(kind, RAMP_KIND_AXIAL);
        assert_eq!(decoded[0].0, 0.0);
        assert_eq!(decoded[1].0, 1.0);
        assert_eq!(decoded[0].1, [1.0, 1.0, 1.0, 1.0], "aa=1 → 预乘不变");
        assert_eq!(decoded[1].1, [0.0, 0.0, 0.0, 0.0], "aa=0 → 全 0");
    }

    /// 两端同色（含 alpha）⇒ 空表（调用方按单色画，保证与老路径逐像素一致）。
    #[test]
    fn identical_colors_collapse_to_solid() {
        let stops = [gs(0.0, 0.4), gs(0.62, 0.4), gs(1.0, 0.4)];
        assert!(gradient_to_ramp(&stops, RAMP_KIND_AXIAL, 0.0, 0.0).is_empty());
    }

    /// 两个停点同 `at` ⇒ 硬边：两个都要留在表里（片元的 span 保护负责不除零）。
    #[test]
    fn duplicate_at_keeps_hard_edge() {
        let stops = [gs(0.0, 1.0), gs(0.5, 1.0), gs(0.5, 0.0), gs(1.0, 0.0)];
        let ramp = gradient_to_ramp(&stops, RAMP_KIND_AXIAL, 0.0, 0.0);
        let (count, _, decoded) = decode(&ramp);
        assert_eq!(count, 4, "硬边的两个停点都得留");
        assert_eq!(decoded[1].0, 0.5);
        assert_eq!(decoded[2].0, 0.5);
        assert_eq!(decoded[1].1[3], 1.0);
        assert_eq!(decoded[2].1[3], 0.0);
    }

    /// NaN/∞ 的停点被丢弃；丢掉之后不足 2 个 ⇒ 空表。
    #[test]
    fn nan_stops_dropped() {
        let bad = crate::shapes::GradientStop::new(f32::NAN, white(1.0));
        let stops = [bad, gs(0.0, 1.0), gs(1.0, 0.0)];
        let ramp = gradient_to_ramp(&stops, RAMP_KIND_AXIAL, 0.0, 0.0);
        assert_eq!(decode(&ramp).0, 2);
        let only_one = [bad, gs(0.0, 1.0)];
        assert!(gradient_to_ramp(&only_one, RAMP_KIND_AXIAL, 0.0, 0.0).is_empty());
    }

    /// 停点数被压到 `RAMP_MAX_STOPS` 以内（片元的扫描循环有界）。
    #[test]
    fn gradient_stops_capped_at_max() {
        let stops: Vec<crate::shapes::GradientStop> = (0..500)
            .map(|i| gs(i as f32 / 499.0, i as f32 / 499.0))
            .collect();
        let ramp = gradient_to_ramp(&stops, RAMP_KIND_AXIAL, 0.0, 0.0);
        assert!(decode(&ramp).0 <= RAMP_MAX_STOPS);
    }

    /// kind 1（折线弧长）：归一化 `at` 按总弧长换算成 px。
    #[test]
    fn arc_kind_scales_stops_by_total_length() {
        let stops = [gs(0.0, 1.0), gs(1.0, 0.0)];
        let ramp = gradient_to_ramp(&stops, RAMP_KIND_ARC, 0.0, 120.0);
        let (_, kind, decoded) = decode(&ramp);
        assert_eq!(kind, RAMP_KIND_ARC);
        assert_eq!(decoded[0].0, 0.0);
        assert!((decoded[1].0 - 120.0).abs() < 1e-4, "末个 at = 总弧长");
    }

    /// 同停点、不同尺寸/位置的矩形共用一条色带（角度在表头、形状盒在实例）。
    #[test]
    fn same_stops_dedupe_across_sizes() {
        let mut batch = super::DrawBatch::new();
        let a = [gs(0.0, 1.0), gs(1.0, 0.0)];
        batch.rect_gradient(
            Pos::new(0.0, 0.0),
            100.0,
            50.0,
            LinearGradient::vertical(&a),
        );
        let after_first = batch.ramps.len();
        assert!(after_first > 0);
        batch.rect_gradient(
            Pos::new(300.0, 120.0),
            448.0,
            252.0,
            LinearGradient::vertical(&a),
        );
        assert_eq!(batch.ramps.len(), after_first, "不同尺寸不该各存一份色带");
        assert_eq!(batch.instance_data.len(), 2);
        assert!(batch.instance_data.iter().all(|i| i.grad > 0));
    }

    /// 角度不同 ⇒ 表头不同 ⇒ 不同色带。
    #[test]
    fn different_angle_allocates_new_ramp() {
        let mut batch = super::DrawBatch::new();
        let a = [gs(0.0, 1.0), gs(1.0, 0.0)];
        batch.rect_gradient(
            Pos::new(0.0, 0.0),
            100.0,
            50.0,
            LinearGradient::vertical(&a),
        );
        let first = batch.ramps.len();
        batch.rect_gradient(
            Pos::new(0.0, 0.0),
            100.0,
            50.0,
            LinearGradient::horizontal(&a),
        );
        assert!(batch.ramps.len() > first, "角度是色带身份的一部分");
    }

    /// 三种 kind 共用一张表，互不污染（折线 kind1 / 矩形 kind0 / 线段 kind2）。
    #[test]
    fn three_kinds_share_one_table() {
        let mut batch = super::DrawBatch::new();
        let two = [gs(0.0, 1.0), gs(1.0, 0.0)];
        batch.rect_gradient(
            Pos::new(0.0, 0.0),
            40.0,
            20.0,
            LinearGradient::vertical(&two),
        );
        batch.line_gradient(0.0, 0.0, 60.0, 0.0, 4.0, &two);
        batch.instance_line_chain_colors(
            &[(0.0, 0.0), (10.0, 0.0)],
            2.0,
            &[white(1.0), white(0.0)],
        );
        let mut kinds = Vec::new();
        for inst in &batch.instance_data {
            let base = (inst.grad - 1) as usize * 4;
            kinds.push(batch.ramps[base + 1]);
        }
        kinds.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(
            kinds,
            vec![RAMP_KIND_AXIAL, RAMP_KIND_ARC, RAMP_KIND_SEGMENT]
        );
    }

    /// 退化输入不 panic：0/1 停点、零尺寸、NaN 角度。
    #[test]
    fn gradient_degenerate_inputs_do_not_panic() {
        let mut batch = super::DrawBatch::new();
        batch.rect_gradient(
            Pos::new(0.0, 0.0),
            40.0,
            20.0,
            LinearGradient::vertical(&[]),
        );
        batch.rect_gradient(
            Pos::new(0.0, 0.0),
            40.0,
            20.0,
            LinearGradient::vertical(&[gs(0.0, 1.0)]),
        );
        batch.rect_gradient(
            Pos::new(0.0, 0.0),
            0.0,
            20.0,
            LinearGradient::vertical(&[gs(0.0, 1.0), gs(1.0, 0.0)]),
        );
        let two = [gs(0.0, 1.0), gs(1.0, 0.0)];
        batch.rect_gradient(
            Pos::new(0.0, 0.0),
            40.0,
            20.0,
            LinearGradient::at(f32::NAN, &two),
        );
        // 空停点：不画；单停点：按单色画（无渐变，grad == 0）；零尺寸：与单色路径同行为；
        // NaN 角：按 0° 画（仍然是渐变）。
        assert_eq!(
            batch.instance_data.len(),
            3,
            "单停点 / 零尺寸 / NaN 角 各 1 个"
        );
        assert_eq!(batch.instance_data[0].grad, 0, "单停点走单色");
        assert!(batch.instance_data[1].grad > 0);
        assert!(batch.instance_data[2].grad > 0, "NaN 角仍能画渐变");

        // 零尺寸必须与单色路径**行为一致**（不多也不少画一个实例）。
        let mut solid = super::DrawBatch::new();
        solid.rectangle(Pos::new(0.0, 0.0), 0.0, 20.0, Some(white(1.0)));
        let mut grad = super::DrawBatch::new();
        grad.rect_gradient(
            Pos::new(0.0, 0.0),
            0.0,
            20.0,
            LinearGradient::vertical(&two),
        );
        assert_eq!(
            solid.instance_data.len(),
            grad.instance_data.len(),
            "零尺寸：渐变与单色不得分歧"
        );
    }
}
