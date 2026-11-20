//! **一个基于 vireo 的迷你即时模式 UI 框架** —— 控件、布局、动效、命中测试。
//!
//! 跑法：`cargo run --release --example ui_kit`
//!
//! 这不是要成为框架：vireo 只负责"这一帧怎么画"，本文件在上面搭了一层约 400 行的
//! 立即模式 UI（panel / stat / slider / toggle / segmented / button / 大按钮），
//! 用来说明一个真实界面需要的东西它都有。界面分两页（左栏图标或 `Tab` 切换）：
//!
//! - **仪表盘**：统计卡、可拖滑块、开关、分段选择、定时动画的"轨道场"与波形；
//! - **设置**：默认只有一个「管道」开关（关）；打开后才展开它的两个属性 ——
//!   壁厚（薄/中/厚，默认中）与高度（低/中/高，默认中），面板高度一起做展开动画。
//!   管道开 + 壁厚=薄 + 高度=高 时「天哪，太棒了！」才会出现 —— 点一下：闪白、彩条撕裂、
//!   按钮上的字打转、彩纸越爆越多；点多了自动下彩纸雨，而且越点越不清醒（`chaos` 的回落
//!   目标随点击数抬高），没有进度条也没有上限提示 —— 只有越来越花的画面。
//!
//! 磕大了会切到 **离屏 → 自定义材质** 的链路（`WARP_WGSL` / `TRIP_WGSL`）：先把整页画进
//! `OffscreenCanvas`，再用"镜头鼓起 + 漩涡 + 波纹 + 色散 + 色相旋转"的材质贴回窗口，
//! 最后叠一层加色混合的六瓣万花筒；强度由 `chaos` 驱动。
//!
//! 点满 15 次「天哪，太棒了！」触发**最终大爆炸**：主窗口切成无边框全屏 + 置顶，
//! 用纯图元（火球 / 三层冲击波 / 96 道星芒 / 220 个火花点）炸满整屏，3.2 秒后退出进程。
//! 这一段刻意不碰自定义材质，只走和 UI 相同的逻辑像素坐标 —— 能画 UI 就一定能画它。
//!
//! 框架能力：
//!
//! - **SDF 形状**：圆角面板、环形进度、发光圆点、虚线弧；
//! - **渐变**：卡片、按钮、轨道都用 `LinearGradient`；
//! - **动效**：hover/press 的数值缓动、随时间旋转的轨道、波形折线、彩纸物理；
//! - **命中测试**：矩形包含 + 按下/释放边沿，滑块拖拽离开区域仍跟随；
//! - **文字**：标题/数值/提示混排，`gpu.text().measure` 做居中；
//! - **批次**：整页界面一个 `DrawBatch`，一次 `win.draw`。
//!
//! 操作：鼠标点按钮/开关/分段；拖滑块；`Tab` 切页；`空格` 仪表盘暂停 / 设置页按
//! 「天哪，太棒了！」；`R` 复位。

use std::collections::HashMap;
use std::f32::consts::{PI, TAU};

use vireo::prelude::*;

const W: u32 = 1120;
const H: u32 = 700;

// ---------------------------------------------------------------- 调色板

/// sRGB hex → 线性 `Color`。
///
/// vireo 的颜色是**线性空间值**，着色器直接输出、由 sRGB 表面编码；直接把
/// `0xRRGGBB / 255` 当颜色用会偏亮发灰。这里统一按设计师习惯给 sRGB hex。
fn lin_channel(v: u8) -> f32 {
    let c = v as f32 / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn rgb(hex: u32) -> Color {
    Color::new(
        lin_channel(((hex >> 16) & 0xff) as u8),
        lin_channel(((hex >> 8) & 0xff) as u8),
        lin_channel((hex & 0xff) as u8),
        1.0,
    )
}

fn rgba(hex: u32, a: f32) -> Color {
    rgb(hex).with_alpha(a)
}

// 深色玻璃 + 青/紫双霓虹。
const BG: u32 = 0x05070d;
const PANEL: u32 = 0x080d18;
const PANEL_HI: u32 = 0x0e1526;
const STROKE: u32 = 0x1e2739;
const TEXT: u32 = 0xe8eefc;
const DIM: u32 = 0x7c88a6;
const ACCENT: u32 = 0x4de2ff; // 青
const ACCENT2: u32 = 0xa06bff; // 紫

fn accent(a: f32) -> Color {
    rgba(ACCENT, a)
}
fn accent2(a: f32) -> Color {
    rgba(ACCENT2, a)
}

/// HSV → 线性 RGB（0..1）。画彩色轨道/光点用。
fn hsv(h: f32, s: f32, v: f32) -> Color {
    let h = (h.rem_euclid(1.0)) * 6.0;
    let i = h.floor();
    let f = h - i;
    let p = v * (1.0 - s);
    let q = v * (1.0 - s * f);
    let t = v * (1.0 - s * (1.0 - f));
    let (r, g, b) = match i as i32 % 6 {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    // HSV 是 sRGB 空间的直觉值，转成线性再交给渲染器。
    let to_lin = |c: f32| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    Color::new(to_lin(r), to_lin(g), to_lin(b), 1.0)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// 朝目标缓动（`dt` 是秒，`speed` 越大越快）。
fn approach(cur: &mut f32, target: f32, dt: f32, speed: f32) {
    let k = 1.0 - (-dt * speed).exp();
    *cur = lerp(*cur, target, k.clamp(0.0, 1.0));
}

// ---------------------------------------------------------------- 着色器

/// 屏幕扭曲材质：把整页 UI 先画进离屏纹理，再用这个材质把纹理重新采样回来 ——
/// 镜头鼓起 + 中心漩涡 + 径向波纹 + 色散 + 整体色相旋转，强度由 `chaos` 驱动。
const WARP_WGSL: &str = r#"
struct Warp {
    time: f32,
    amp: f32,
    lens: f32,
    chroma: f32,
};

fn hue_rotate(c: vec3<f32>, a: f32) -> vec3<f32> {
    let k = vec3<f32>(0.57735027);
    let ca = cos(a);
    return c * ca + cross(k, c) * sin(a) + k * dot(k, c) * (1.0 - ca);
}

fn material_main(in: MaterialInput) -> vec4<f32> {
    let uv = in.base_uv;
    let p = uv - vec2<f32>(0.5);
    let r = max(length(p), 1e-4);
    let a = u_warp.amp;

    // 镜头：中心朝外鼓
    let lens = p * (1.0 - u_warp.lens * (1.0 - r) * (1.0 - r));
    // 漩涡：越靠中心转得越多
    let ang = a * 1.6 * (1.0 - r) * (1.0 - r);
    let cs = vec2<f32>(cos(ang), sin(ang));
    let swirl = vec2<f32>(lens.x * cs.x - lens.y * cs.y, lens.x * cs.y + lens.y * cs.x);
    // 径向波纹（两个频率，避免看起来像规则水波）
    let ripple = sin(r * 44.0 - u_warp.time * 9.0) * 0.012 * a
               + sin(r * 13.0 + u_warp.time * 2.0) * 0.020 * a;
    let q = vec2<f32>(0.5) + swirl + (p / r) * ripple;

    // 色散：R / B 反向偏移
    let ca = u_warp.chroma * 0.008;
    let cr = vireo_base_sample(q + vec2<f32>(ca, 0.0)).r;
    let cg = vireo_base_sample(q).g;
    let cb = vireo_base_sample(q - vec2<f32>(ca, 0.0)).b;
    var col = vec3<f32>(cr, cg, cb);

    // 磕大了：整体色相旋转 + 亮度抽吸
    col = hue_rotate(col, a * 2.4 * sin(u_warp.time * 1.3));
    let pulse = 1.0 + 0.35 * a * sin(u_warp.time * 7.0);
    col = clamp(col * pulse, vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(col, 1.0);
}
"#;

/// 迷幻叠加材质：6 瓣万花筒 + 等离子波，加色叠加在整页之上，`chaos` 越高越亮。
const TRIP_WGSL: &str = r#"
struct Trip {
    time: f32,
    amp: f32,
    w: f32,
    h: f32,
};

fn hsv2rgb(h: f32, s: f32, v: f32) -> vec3<f32> {
    let k = vec3<f32>(1.0, 2.0 / 3.0, 1.0 / 3.0);
    let p = abs(fract(vec3<f32>(h) + k) * 6.0 - 3.0);
    return v * mix(vec3<f32>(1.0), clamp(p - 1.0, vec3<f32>(0.0), vec3<f32>(1.0)), s);
}

fn material_main(in: MaterialInput) -> vec4<f32> {
    let uv = in.local_pos / vec2<f32>(u_trip.w, u_trip.h);
    let p = (uv - vec2<f32>(0.5)) * vec2<f32>(1.7, 1.0);
    let r = max(length(p), 1e-4);
    let a = atan2(p.y, p.x);
    // 6 瓣万花筒折叠
    let seg = 6.0;
    let folded = abs(fract(a / 6.2831853 * seg + 0.5) - 0.5) * 2.0;
    let kp = vec2<f32>(cos(folded * 6.2831853 / seg * 0.5), sin(folded * 6.2831853 / seg * 0.5)) * r;
    let t = u_trip.time;
    let w = sin(kp.x * 16.0 + t * 2.2) + sin(kp.y * 13.0 - t * 1.8) + sin(r * 26.0 - t * 3.1);
    let hue = fract(0.55 + w * 0.13 + t * 0.09 + r * 0.35);
    let col = hsv2rgb(hue, 0.9, 1.0);
    let v = smoothstep(1.1, 0.15, r) * u_trip.amp;
    // alpha 由引擎再乘一次（预乘），这里只给颜色与覆盖度
    return vec4<f32>(col, v * 0.38);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct WarpParams {
    time: f32,
    amp: f32,
    lens: f32,
    chroma: f32,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct TripParams {
    time: f32,
    amp: f32,
    w: f32,
    h: f32,
}

/// 最终爆炸：纯图元画在窗口逻辑像素上（圆 / 圆环 / 射线 / 火花点 + 神光文本），
/// 不经过材质与全屏尺寸换算 —— UI 能画出来，它就一定能画出来。
fn boom_frame(ctx: &LoopContext, bwin: &vireo::window::VireoWindow, t: f32) {
    let gpu = ctx.app().gpu();
    let (bw, bh) = bwin.layout_size().logical();
    let (w, h) = (bw as f32, bh as f32);
    let (cx, cy) = (w * 0.5, h * 0.5);
    let fade = (1.0 - t / BOOM_SECS).clamp(0.0, 1.0);
    let mut b = DrawBatch::new();

    // 暗幕
    draw_rectangle(
        &mut b,
        Pos::new(0.0, 0.0),
        w,
        h,
        Some(Color::new(0.0, 0.0, 0.0, 0.55)),
    );

    // 白闪（前 ~0.3s）
    let flash = (1.0 - t / 0.28).clamp(0.0, 1.0);
    if flash > 0.0 {
        draw_rectangle(
            &mut b,
            Pos::new(0.0, 0.0),
            w,
            h,
            Some(rgba(0xffffff, 0.92 * flash * flash)),
        );
    }

    // 火球：十层同心圆，半径暴涨、尾声收
    let core = (40.0 + t * 950.0) * (0.6 + 0.4 * fade);
    for k in (0..10).rev() {
        let f = k as f32 / 9.0;
        let r = core * (0.35 + 0.65 * f);
        let a = (1.0 - f) * 0.5 * fade;
        draw_circle(
            &mut b,
            Pos::new(cx, cy),
            r,
            Some(hsv(0.06 + f * 0.09, 0.85, 1.0).with_alpha(a)),
        );
    }

    // 三圈冲击波
    for i in 0..3 {
        let ti = t - i as f32 * 0.13;
        if ti > 0.0 {
            let r = ti * 900.0;
            let a = (1.0 - ti / BOOM_SECS).clamp(0.0, 1.0) * 0.9;
            let th = (11.0 - ti * 2.2).max(1.0);
            draw_circle_outline(
                &mut b,
                Pos::new(cx, cy),
                r,
                th,
                Some(hsv((0.55 + i as f32 * 0.12).fract(), 0.8, 1.0).with_alpha(a)),
                128,
            );
        }
    }

    // 96 条星芒
    for i in 0..96 {
        let fi = i as f32;
        let ang = fi / 96.0 * TAU + (fi * 12.9898).sin() * 0.55;
        let sp = 700.0 + (fi * 78.233).sin().abs() * 1500.0;
        let len = (t * sp).max(20.0);
        let wd = (1.5 + (fi * 3.7).sin().abs() * 5.0) * fade;
        let col = hsv((fi * 0.137).fract(), 0.9, 1.0).with_alpha(0.9 * fade);
        draw_line(
            &mut b,
            cx + ang.cos() * len * 0.08,
            cy + ang.sin() * len * 0.08,
            cx + ang.cos() * len,
            cy + ang.sin() * len,
            wd,
            Some(col),
        );
    }

    // 220 个火花点（黄金角散布 + 重力）
    for i in 0..220 {
        let fi = i as f32;
        let ang = fi * 2.399_963;
        let sp = 400.0 + (fi * 91.7).sin().abs() * 1700.0;
        let dist = t * sp;
        let x = cx + ang.cos() * dist;
        let y = cy + ang.sin() * dist + 520.0 * t * t;
        let a = 0.95 * fade;
        let r = 1.2 + (fi * 0.7).sin().abs() * 3.2;
        draw_circle(
            &mut b,
            Pos::new(x, y),
            r,
            Some(hsv((fi * 0.137).fract(), 0.85, 1.0).with_alpha(a)),
        );
    }

    // ---- 神圣文本：炸开中心浮出「天哪，太棒了！」----
    let appear = ((t - 0.10) / 0.40).clamp(0.0, 1.0);
    let gone = (1.0 - ((t - 2.35).max(0.0)) / 0.85).clamp(0.0, 1.0);
    if appear > 0.0 && gone > 0.0 {
        // 爆出瞬间的过冲，然后落回；同时从下方"升"上来
        let punch = 1.0 + 0.38 * (1.0 - appear) * (1.0 - appear);
        let base = (w.min(h) * 0.17) * appear * punch;
        let rise = (1.0 - appear) * base * 0.45;
        let (tx, ty) = (cx, cy + rise);
        let gold = rgba(0xffe9b0, 1.0);

        // 神光：28 道缓慢旋转的细长光楔（压暗一点，别把字盖了）
        let spin = t * 0.35;
        for i in 0..28 {
            let fi = i as f32;
            let a = spin + fi / 28.0 * TAU;
            let wob = 0.75 + 0.25 * (fi * 7.3).sin();
            let len = w.min(h) * 0.62 * appear * wob;
            let half_w = len * 0.022;
            let (ca, sa) = (a.cos(), a.sin());
            draw_polygon(
                &mut b,
                &[
                    (tx + ca * len * 0.04, ty + sa * len * 0.04),
                    (tx + ca * len - sa * half_w, ty + sa * len + ca * half_w),
                    (tx + ca * len + sa * half_w, ty + sa * len - ca * half_w),
                ],
                Some(hsv(0.11, 0.55, 1.0).with_alpha(0.06 * appear * gone)),
            );
        }

        // 光环
        for k in 0..3 {
            let rr = w.min(h) * (0.11 + 0.03 * k as f32) * (0.75 + 0.45 * appear);
            draw_circle_outline(
                &mut b,
                Pos::new(tx, ty),
                rr,
                1.0 + k as f32 * 0.8,
                Some(gold.with_alpha(0.35 * appear * gone)),
                96,
            );
        }

        // 字的底衬：几层黑圆，把字从爆炸里"抠"出来
        for k in 0..5 {
            let rr = base * (1.5 + 0.22 * k as f32);
            draw_circle(
                &mut b,
                Pos::new(tx, ty),
                rr,
                Some(Color::new(0.0, 0.0, 0.0, 0.16 * appear * gone)),
            );
        }

        // 文本：暗描边 + 三层金色光晕 + 实心
        let label = "天哪，太棒了！";
        let layers = [
            (1.035, 0.85, rgba(0x1a0d00, 1.0)),
            (1.34, 0.10, gold),
            (1.16, 0.18, gold),
            (1.0, 1.0, gold),
        ];
        for (scale, alpha, color) in layers {
            let size = base * scale;
            let def = TextDef::default().font_size(size);
            let (tw, th) = gpu.text().measure(label, &def);
            draw_text(
                &mut b.texts,
                label,
                Pos::new(tx - tw * 0.5, ty - th * 0.5),
                def,
                TextOverride::from_color(color.with_alpha(alpha * appear * gone)),
            );
        }

        // 上下两道金线
        let lw = w.min(h) * 0.34 * appear;
        for s in [-1.0f32, 1.0] {
            let ly = ty + s * base * 0.78;
            draw_line(
                &mut b,
                tx - lw,
                ly,
                tx + lw,
                ly,
                1.5,
                Some(gold.with_alpha(0.55 * appear * gone)),
            );
        }
    }

    bwin.draw(Color::new(0.0, 0.0, 0.0, 1.0), &[&b]);
}

// ---------------------------------------------------------------- 状态

/// 点够这么多下，触发最终大爆炸（屏幕炸完程序退出）。
const FINALE_CLICKS: u32 = 15;
/// 爆炸持续时长（秒）。
const BOOM_SECS: f32 = 3.2;

/// 一句比一句长的台词（点「天哪，太棒了！」轮换）。
const SHOUTS: [&str; 8] = [
    "天哪，太棒了！",
    "天哪，太棒了！！",
    "天哪，太棒了！！！",
    "天哪天哪，太棒了！！！",
    "天 哪，太 棒 了 ！",
    "天哪？！这也太棒了吧？！",
    "天哪天哪天哪天哪，太棒了！！！！",
    "天哪——太棒了！太棒了！太棒了！！！",
];

const WALLS: [&str; 3] = ["薄", "中", "厚"];
const HEIGHTS: [&str; 3] = ["低", "中", "高"];

/// 「天哪，太棒了！」的出现条件：管道开、壁厚选"薄"、高度选"高"。
fn wow_unlocked(st: &State) -> bool {
    st.pipe && st.wall == 0 && st.height == 2
}

struct Confetti {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    life: f32,
    max_life: f32,
    hue: f32,
    r: f32,
}

/// 只为彩纸随机，不引第三方依赖。
fn rand01(seed: &mut u32) -> f32 {
    *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
    (*seed >> 8) as f32 / 16_777_216.0
}

struct State {
    /// 当前页：0 = 轨道场，1 = 设置。
    page: usize,
    /// 动画时间（受 `animate` 开关控制）。
    t: f32,
    speed: f32,
    glow: f32,
    hue: f32,
    wave: f32,
    animate: bool,
    grid: bool,
    quality: usize,
    pressed_count: u32,
    // ---- 设置页 ----
    /// 管道：开 / 关。
    pipe: bool,
    /// 壁厚：薄(0) / 中(1) / 厚(2)。
    wall: usize,
    /// 高度：高(0) / 中(1) / 低(2)。
    height: usize,
    /// 狂乱度：点击尖峰，缓慢回落；越点回落目标越高。
    chaos: f32,
    /// 闪白（点击瞬间的爆闪，快速衰减）。
    flash: f32,
    /// 当前按钮台词（每次点击随机拼一句，越拼越长）。
    shout: String,
    clicks: u32,
    confetti: Vec<Confetti>,
    seed: u32,
}

impl Default for State {
    fn default() -> Self {
        Self {
            page: 0,
            t: 0.0,
            speed: 0.55,
            glow: 0.62,
            hue: 0.52,
            wave: 0.5,
            animate: true,
            grid: true,
            quality: 2,
            pressed_count: 0,
            pipe: false,
            wall: 1,
            height: 1,
            chaos: 0.0,
            flash: 0.0,
            shout: SHOUTS[0].to_string(),
            clicks: 0,
            confetti: Vec::new(),
            seed: 0x9e37_79b9,
        }
    }
}

// ---------------------------------------------------------------- 迷你 UI 框架

/// 跨帧保留的交互/动画状态（**必须**跨帧，否则拖拽丢失、缓动每帧从零开始抽搐）。
#[derive(Default)]
struct Persist {
    /// 每个控件的**值**缓动（开关滑块位置、分段选中位置），按稳定 id 存。
    anim: HashMap<&'static str, f32>,
    /// 每个控件的 **hover** 缓动。与 `anim` 分开存：同一个 id 的 hover 与值动画
    /// 若共用一项会互相覆盖，表现为控件持续抽搐。
    hover: HashMap<&'static str, f32>,
    /// 正在拖拽/按住的控件。
    active: Option<&'static str>,
}

/// 立即模式上下文：这一帧的绘制批次 + 输入 + 跨帧状态。
struct Ui<'a> {
    gpu: &'a GpuContext,
    batch: DrawBatch,
    mouse: (f32, f32),
    down: bool,
    pressed: bool,
    released: bool,
    dt: f32,
    persist: &'a mut Persist,
}

impl<'a> Ui<'a> {
    fn new(
        gpu: &'a GpuContext,
        mouse: (f32, f32),
        down: bool,
        dt: f32,
        persist: &'a mut Persist,
    ) -> Self {
        Self {
            gpu,
            batch: DrawBatch::new(),
            mouse,
            down,
            pressed: false,
            released: false,
            dt,
            persist,
        }
    }

    fn hovered(&self, r: Rect) -> bool {
        r.contains([self.mouse.0, self.mouse.1])
    }

    /// 控件本帧的 hover 缓动值（把目标 0/1 平滑过去，返回平滑后的值）。
    fn hover_anim(&mut self, id: &'static str, target: f32) -> f32 {
        let cur = self.persist.hover.entry(id).or_insert(0.0);
        approach(cur, target, self.dt, 18.0);
        *cur
    }

    // ---- 基础绘制 ----

    /// 面板：垂直渐变 + 内高光边 + 1px 描边。
    fn panel(&mut self, r: Rect, radius: f32) {
        let stops = [
            GradientStop::new(0.0, rgba(PANEL_HI, 0.96)),
            GradientStop::new(1.0, rgba(PANEL, 0.96)),
        ];
        self.batch.rounded_rect_gradient(
            Pos::new(r.x, r.y),
            r.w,
            r.h,
            radius,
            LinearGradient::vertical(&stops),
        );
        // 顶部 1px 高光（玻璃质感）
        draw_rounded_rect(
            &mut self.batch,
            Pos::new(r.x + radius * 0.5, r.y + 1.0),
            r.w - radius,
            1.0,
            0.5,
            Some(rgba(0xffffff, 0.05)),
        );
        draw_rounded_rect_outline(
            &mut self.batch,
            Pos::new(r.x, r.y),
            r.w,
            r.h,
            radius,
            1.0,
            Some(rgba(STROKE, 0.9)),
            8,
        );
    }

    /// 文本左对齐。
    fn text(&mut self, s: &str, x: f32, y: f32, size: f32, color: Color) {
        draw_text(
            &mut self.batch.texts,
            s,
            Pos::new(x, y),
            TextDef::default().font_size(size),
            TextOverride::from_color(color),
        );
    }

    /// 文本居中（用排版度量，不是估算）。
    fn text_center(&mut self, s: &str, cx: f32, cy: f32, size: f32, color: Color) {
        let def = TextDef::default().font_size(size);
        let (w, h) = self.gpu.text().measure(s, &def);
        draw_text(
            &mut self.batch.texts,
            s,
            Pos::new(cx - w * 0.5, cy - h * 0.5),
            def,
            TextOverride::from_color(color),
        );
    }

    // ---- 控件 ----

    /// 统计卡：标题 + 大号数值 + 环形进度。
    fn stat(&mut self, r: Rect, label: &str, value: f32, hue: f32) {
        self.panel(r, 10.0);

        let ring_c = (r.x + 46.0, r.y + r.h * 0.5);
        let ring_r = 24.0;

        // 轨道
        draw_circle_outline(
            &mut self.batch,
            Pos::new(ring_c.0, ring_c.1),
            ring_r,
            3.0,
            Some(rgba(STROKE, 0.8)),
            64,
        );
        // 进度弧（从 12 点方向顺时针）
        let col = hsv(hue, 0.75, 1.0);
        draw_arc(
            &mut self.batch,
            Pos::new(ring_c.0, ring_c.1),
            ring_r,
            -PI * 0.5,
            -PI * 0.5 + TAU * value.clamp(0.0, 1.0),
            3.0,
            Some(col),
            64,
        );
        self.text_center(
            &format!("{}", (value * 100.0).round() as i32),
            ring_c.0,
            ring_c.1,
            12.0,
            rgba(TEXT, 0.9),
        );

        self.text(label, r.x + 86.0, r.y + 22.0, 12.5, rgba(DIM, 1.0));
        let bar = Rect::new(r.x + 86.0, r.y + 44.0, r.w - 106.0, 6.0);
        draw_rounded_rect(
            &mut self.batch,
            Pos::new(bar.x, bar.y),
            bar.w,
            bar.h,
            3.0,
            Some(rgba(STROKE, 0.7)),
        );
        draw_rounded_rect(
            &mut self.batch,
            Pos::new(bar.x, bar.y),
            bar.w * value.clamp(0.0, 1.0),
            bar.h,
            3.0,
            Some(rgba(ACCENT, 0.85)),
        );
    }

    /// 滑块：轨道 + 已填充段 + 发光旋钮，拖拽时保持跟随。
    fn slider(&mut self, r: Rect, id: &'static str, label: &str, v: &mut f32, lo: f32, hi: f32) {
        let track = Rect::new(r.x, r.y + 26.0, r.w, 6.0);
        // 命中区覆盖"标签 + 轨道"整行，方便按下去就拖
        let hit = Rect::new(r.x - 10.0, r.y - 4.0, r.w + 20.0, 48.0);
        let hover = self.hover_anim(id, if self.hovered(hit) { 1.0 } else { 0.0 });

        let mut dragging = self.persist.active == Some(id) && self.down;
        if self.pressed && self.hovered(hit) {
            self.persist.active = Some(id);
            dragging = true;
        }
        if dragging {
            let t = ((self.mouse.0 - track.x) / track.w).clamp(0.0, 1.0);
            *v = lerp(lo, hi, t);
        }
        if !self.down && self.persist.active == Some(id) {
            self.persist.active = None;
        }

        let t = ((*v - lo) / (hi - lo)).clamp(0.0, 1.0);
        self.text(label, r.x, r.y, 12.0, rgba(DIM, 1.0));
        self.text(
            &format!("{:.2}", *v),
            r.x + r.w - 42.0,
            r.y,
            12.0,
            rgba(TEXT, if 0.55 + hover * 0.45 > 0.5 { 0.9 } else { 0.9 }),
        );

        draw_rounded_rect(
            &mut self.batch,
            Pos::new(track.x, track.y),
            track.w,
            track.h,
            3.0,
            Some(rgba(STROKE, 0.85)),
        );
        let stops = [
            GradientStop::new(0.0, accent(0.9)),
            GradientStop::new(1.0, accent2(0.9)),
        ];
        let filled = (track.w * t).max(1.0);
        self.batch.rounded_rect_gradient(
            Pos::new(track.x, track.y),
            filled,
            track.h,
            3.0,
            LinearGradient::horizontal(&stops),
        );

        // 旋钮：外圈光晕 + 实心圆
        let kx = track.x + track.w * t;
        let ky = track.y + track.h * 0.5;
        let glow_r = 10.0 + 4.0 * hover;
        draw_circle(
            &mut self.batch,
            Pos::new(kx, ky),
            glow_r,
            Some(accent(0.10 + 0.12 * hover)),
        );
        draw_circle(
            &mut self.batch,
            Pos::new(kx, ky),
            6.0,
            Some(rgba(0xffffff, 0.95)),
        );
        draw_circle_outline(
            &mut self.batch,
            Pos::new(kx, ky),
            6.0,
            1.5,
            Some(accent(0.95)),
            24,
        );
    }

    /// 开关：胶囊轨道 + 滑动的圆点。
    fn toggle(&mut self, r: Rect, id: &'static str, label: &str, v: &mut bool) {
        let sw = Rect::new(r.x + r.w - 46.0, r.y, 46.0, 24.0);
        let hit = Rect::new(r.x, r.y - 4.0, r.w, 32.0);
        let hover = self.hover_anim(id, if self.hovered(hit) { 1.0 } else { 0.0 });

        if self.pressed && self.hovered(hit) {
            *v = !*v;
        }
        self.text(label, r.x, r.y + 3.0, 12.5, rgba(TEXT, 0.92));

        let target = if *v { 1.0 } else { 0.0 };
        let cur = self.persist.anim.entry(id).or_insert(target);
        approach(cur, target, self.dt, 20.0);
        let t = *cur;

        let track_col = if *v {
            rgba(ACCENT, 0.30 + 0.10 * hover)
        } else {
            rgba(STROKE, 0.9)
        };
        draw_rounded_rect(
            &mut self.batch,
            Pos::new(sw.x, sw.y),
            sw.w,
            sw.h,
            sw.h * 0.5,
            Some(track_col),
        );
        let kx = sw.x + sw.h * 0.5 + (sw.w - sw.h) * t;
        let ky = sw.y + sw.h * 0.5;
        if *v {
            draw_circle(&mut self.batch, Pos::new(kx, ky), 10.0, Some(accent(0.18)));
        }
        draw_circle(
            &mut self.batch,
            Pos::new(kx, ky),
            8.0,
            Some(rgba(0xffffff, 0.92)),
        );
    }

    /// 分段选择器。
    fn segmented(&mut self, r: Rect, id: &'static str, labels: &[&str], sel: &mut usize) {
        let n = labels.len();
        let seg_w = r.w / n as f32;
        let hover = self.hover_anim(id, if self.hovered(r) { 1.0 } else { 0.0 });

        draw_rounded_rect(
            &mut self.batch,
            Pos::new(r.x, r.y),
            r.w,
            r.h,
            6.0,
            Some(rgba(STROKE, 0.55)),
        );

        if self.pressed && self.hovered(r) {
            let i = ((self.mouse.0 - r.x) / seg_w).floor().max(0.0) as usize;
            *sel = i.min(n - 1);
        }

        // 选中块（用缓动让它平滑滑动）
        let cur = self.persist.anim.entry(id).or_insert(*sel as f32);
        approach(cur, *sel as f32, self.dt, 22.0);
        let x = r.x + seg_w * *cur;
        let stops = [
            GradientStop::new(0.0, accent(0.55 + 0.2 * hover)),
            GradientStop::new(1.0, accent2(0.55 + 0.2 * hover)),
        ];
        self.batch.rounded_rect_gradient(
            Pos::new(x + 2.0, r.y + 2.0),
            seg_w - 4.0,
            r.h - 4.0,
            6.0,
            LinearGradient::horizontal(&stops),
        );

        for (i, label) in labels.iter().enumerate() {
            let cx = r.x + seg_w * (i as f32 + 0.5);
            let col = if i == *sel {
                rgba(TEXT, 0.98)
            } else {
                rgba(DIM, 0.9)
            };
            self.text_center(label, cx, r.y + r.h * 0.5, 12.0, col);
        }
    }

    /// 按钮：hover 抬升 + 按下内缩，返回本帧是否被点击。
    fn button(&mut self, r: Rect, id: &'static str, label: &str) -> bool {
        let hover = self.hover_anim(id, if self.hovered(r) { 1.0 } else { 0.0 });
        let mut clicked = false;
        if self.pressed && self.hovered(r) {
            self.persist.active = Some(id);
        }
        if self.released && self.persist.active == Some(id) && self.hovered(r) {
            clicked = true;
            self.persist.active = None;
        }

        let pressed = self.persist.active == Some(id) && self.down;
        let lift = if pressed { 1.0 } else { hover * 2.0 };
        let y = r.y - lift;

        draw_rounded_rect(
            &mut self.batch,
            Pos::new(r.x, y + 2.0),
            r.w,
            r.h,
            8.0,
            Some(rgba(0x000000, 0.35)),
        );
        let stops = [
            GradientStop::new(0.0, accent(0.22 + 0.20 * hover)),
            GradientStop::new(1.0, accent2(0.20 + 0.20 * hover)),
        ];
        self.batch.rounded_rect_gradient(
            Pos::new(r.x, y),
            r.w,
            r.h,
            8.0,
            LinearGradient::vertical(&stops),
        );
        draw_rounded_rect_outline(
            &mut self.batch,
            Pos::new(r.x, y),
            r.w,
            r.h,
            8.0,
            1.0,
            Some(accent(0.35 + 0.4 * hover)),
            10,
        );
        self.text_center(
            label,
            r.x + r.w * 0.5,
            y + r.h * 0.5,
            12.5,
            rgba(TEXT, 0.95),
        );
        clicked
    }

    /// 大按钮：点得越多字越大、光晕越彩；chaos 高时按钮自己抖、文字绕中心打转。
    fn big_button(
        &mut self,
        r: Rect,
        id: &'static str,
        label: &str,
        heat: f32,
        hue: f32,
        t: f32,
        chaos: f32,
    ) -> bool {
        let hover = self.hover_anim(id, if self.hovered(r) { 1.0 } else { 0.0 });
        let mut clicked = false;
        if self.pressed && self.hovered(r) {
            self.persist.active = Some(id);
        }
        if !self.down && self.persist.active == Some(id) {
            if self.hovered(r) {
                clicked = true;
            }
            self.persist.active = None;
        }
        let pressed = self.down && self.persist.active == Some(id) && self.hovered(r);
        let lift = if pressed { 2.0 } else { hover * 3.0 };
        // 点得越多越抖；chaos 高时整个按钮绕自己打转
        let wild = ((heat * 0.35).min(4.0) + chaos * 6.0).min(9.0);
        let jx = (t * 131.0).sin() * wild;
        let jy = (t * 173.0).cos() * wild * 0.5;
        let y = r.y - lift + jy;
        let x = r.x + jx;
        let spin = (t * 21.0).sin() * 0.10 * chaos;

        let glow = 0.35 + 0.45 * (heat * 0.08).min(1.2) + 0.25 * hover;
        for k in (0..6).rev() {
            let f = k as f32 / 5.0;
            draw_rounded_rect(
                &mut self.batch,
                Pos::new(x - 6.0 * f, y - 6.0 * f),
                r.w + 12.0 * f,
                r.h + 12.0 * f,
                12.0 + 6.0 * f,
                Some(hsv(hue + f * 0.08, 0.7, 1.0).with_alpha(glow * 0.012)),
            );
        }
        let heat01 = (heat * 0.05).min(1.0);
        let stops = [
            GradientStop::new(0.0, accent(0.30 + 0.25 * hover + 0.2 * heat01)),
            GradientStop::new(1.0, accent2(0.28 + 0.25 * hover + 0.2 * heat01)),
        ];
        self.batch.rounded_rect_gradient(
            Pos::new(x, y),
            r.w,
            r.h,
            8.0,
            LinearGradient::vertical(&stops),
        );
        draw_rounded_rect_outline(
            &mut self.batch,
            Pos::new(x, y),
            r.w,
            r.h,
            8.0,
            1.5,
            Some(hsv(hue, 0.6, 1.0).with_alpha(0.5 + 0.4 * hover)),
            10,
        );
        let size = 17.0 + (heat * 1.4).min(22.0);
        let wobble = (t * 211.0).sin() * wild * 1.6;
        // 只让文字绕按钮中心打转（按钮本体保持稳定，便于点）
        self.batch.set_pivot(x + r.w * 0.5, y + r.h * 0.5);
        self.batch.set_rad(spin);
        self.text_center(
            label,
            x + r.w * 0.5 + wobble,
            y + r.h * 0.5,
            size,
            rgba(TEXT, 0.98),
        );
        // 复位：后面的绘制（仪表/彩纸/页脚）不再跟着按钮转
        self.batch.set_rad(0.0);
        self.batch.set_pivot(0.0, 0.0);
        clicked
    }
}

// ---------------------------------------------------------------- 主视觉

/// 「轨道场」：三层旋转的虚线弧 + 光点 + 波形，全部随滑块状态变化。
fn visual(ui: &mut Ui, r: Rect, s: &State) {
    ui.panel(r, 12.0);

    let cx = r.x + r.w * 0.5;
    let cy = r.y + r.h * 0.46;
    let base_r = r.h * 0.30;

    // 背景径向光晕（多层低 alpha 叠出平滑衰减；半径控制在面板内，避免溢出发灰）
    for k in (0..10).rev() {
        let f = k as f32 / 9.0;
        draw_circle(
            &mut ui.batch,
            Pos::new(cx, cy),
            base_r * (0.55 + f * 0.95),
            Some(hsv(s.hue, 0.7, 1.0).with_alpha(0.005 + 0.004 * s.glow)),
        );
    }

    // 网格
    if s.grid {
        let step = 34.0;
        let mut x = r.x + 16.0;
        while x < r.x + r.w - 16.0 {
            draw_line(
                &mut ui.batch,
                x,
                r.y + 12.0,
                x,
                r.y + r.h - 12.0,
                1.0,
                Some(rgba(STROKE, 0.22)),
            );
            x += step;
        }
        let mut y = r.y + 12.0;
        while y < r.y + r.h - 12.0 {
            draw_line(
                &mut ui.batch,
                r.x + 12.0,
                y,
                r.x + r.w - 12.0,
                y,
                1.0,
                Some(rgba(STROKE, 0.18)),
            );
            y += step;
        }
    }

    // 三层虚线弧 + 光点
    let segments = [10usize, 8, 6][s.quality.min(2)];
    for ring in 0..3 {
        let rr = base_r * (1.0 - ring as f32 * 0.26);
        let spin = s.t * (0.7 + ring as f32 * 0.45) + ring as f32 * 1.1;

        // 虚线：等分圆弧，隔一个画一个
        for i in 0..segments {
            let gap = TAU / segments as f32;
            let a0 = spin + i as f32 * gap;
            let a1 = a0 + gap * 0.55;
            let col = hsv(s.hue + ring as f32 * 0.08, 0.55, 1.0);
            draw_arc(
                &mut ui.batch,
                Pos::new(cx, cy),
                rr,
                a0,
                a1,
                2.0 + 1.0 * s.glow,
                Some(col.with_alpha(0.30 + 0.35 * s.glow)),
                24,
            );
        }

        // 光点（沿弧运动的"行星"）
        let a = spin * 1.7 + ring as f32 * 2.3;
        let px = cx + rr * a.cos();
        let py = cy + rr * a.sin();
        let col = hsv(s.hue + 0.12 * ring as f32, 0.6, 1.0);
        draw_circle(
            &mut ui.batch,
            Pos::new(px, py),
            5.0 + 4.0 * s.glow,
            Some(col.with_alpha(0.12 + 0.10 * s.glow)),
        );
        draw_circle(
            &mut ui.batch,
            Pos::new(px, py),
            2.6,
            Some(rgba(0xffffff, 0.95)),
        );
    }

    // 中心核
    draw_circle(
        &mut ui.batch,
        Pos::new(cx, cy),
        18.0 + 6.0 * s.glow,
        Some(hsv(s.hue, 0.5, 1.0).with_alpha(0.10 + 0.10 * s.glow)),
    );
    let core = [
        GradientStop::new(0.0, rgba(0xffffff, 0.92)),
        GradientStop::new(1.0, hsv(s.hue, 0.85, 1.0)),
    ];
    ui.batch.circle_gradient(
        Pos::new(cx, cy),
        10.0 + 2.0 * s.glow,
        LinearGradient::at(45.0, &core),
    );

    // 波形折线：两路 sin 叠加，采样密度随 quality
    let n = [48usize, 96, 160][s.quality.min(2)];
    let y0 = r.y + r.h - 44.0;
    let amp = 14.0 + 18.0 * s.wave;
    let pts: Vec<(f32, f32)> = (0..=n)
        .map(|i| {
            let t = i as f32 / n as f32;
            let x = r.x + 20.0 + t * (r.w - 40.0);
            let phase = s.t * (1.6 + s.speed) * TAU * 0.12;
            let y = y0
                + (t * 8.0 * TAU + phase).sin() * amp
                + (t * 21.0 * TAU - phase * 1.7).sin() * amp * 0.35;
            (x, y)
        })
        .collect();
    draw_line_chain(&mut ui.batch, &pts, 2.0, Some(accent(0.75)));

    // 波形下的青紫光带
    let strip = Rect::new(r.x + 20.0, y0 + 26.0, r.w - 40.0, 2.0);
    let stops = [
        GradientStop::new(0.0, accent(0.0)),
        GradientStop::new(0.5, accent2(0.35)),
        GradientStop::new(1.0, accent(0.0)),
    ];
    ui.batch.rect_gradient(
        Pos::new(strip.x, strip.y),
        strip.w,
        strip.h,
        LinearGradient::horizontal(&stops),
    );
}

// ---------------------------------------------------------------- 设置页

/// 设置行：左侧标签 + 副标题，返回右侧控件区。
fn setting_row(ui: &mut Ui, r: Rect, label: &str, sub: &str) -> Rect {
    ui.text(label, r.x, r.y, 15.0, rgba(TEXT, 0.95));
    ui.text(sub, r.x, r.y + 22.0, 11.0, rgba(DIM, 0.85));
    Rect::new(r.x + r.w - 250.0, r.y - 6.0, 250.0, 44.0)
}

/// 页面 1：管道 / 壁厚 / 高度，外加「天哪，太棒了！」。
fn settings_page(ui: &mut Ui, area: Rect, st: &mut State, space_edge: bool) {
    // 展开动画：管道关着就只剩开关，打开才展开壁厚 / 高度
    let open = {
        let cur = ui
            .persist
            .anim
            .entry("pipe_open")
            .or_insert(if st.pipe { 1.0 } else { 0.0 });
        approach(cur, if st.pipe { 1.0 } else { 0.0 }, ui.dt, 16.0);
        *cur
    };
    let collapsed_h = 236.0;
    let full_h = 560.0;
    let panel_h = (collapsed_h + (full_h - collapsed_h) * open).min(area.h);
    let panel = Rect::new(area.x, area.y, area.w, panel_h);
    ui.panel(panel, 12.0);

    ui.text(
        "设置",
        panel.x + 26.0,
        panel.y + 22.0,
        22.0,
        rgba(TEXT, 0.98),
    );
    ui.text("PIPES", panel.x + 80.0, panel.y + 28.0, 11.0, accent(0.9));
    ui.text(
        "三件事决定一根管子的命运",
        panel.x + 26.0,
        panel.y + 50.0,
        11.0,
        rgba(DIM, 0.9),
    );

    let row_w = panel.w - 52.0;

    // 管道：开关（默认关）；壁厚 / 高度是它的属性，开了才展开
    let r0 = Rect::new(panel.x + 26.0, panel.y + 82.0, row_w, 44.0);
    let c0 = setting_row(ui, r0, "管道", "开一根，才有后面的故事");
    ui.toggle(
        Rect::new(c0.x, c0.y + 8.0, c0.w, 24.0),
        "pipe",
        "",
        &mut st.pipe,
    );

    if open > 0.02 {
        let dy = (1.0 - open) * -22.0;
        let row_y = |i: usize| panel.y + 82.0 + i as f32 * 66.0 + dy;

        // 壁厚：薄 / 中 / 厚（默认中）
        let r1 = Rect::new(panel.x + 26.0, row_y(1), row_w, 44.0);
        let c1 = setting_row(ui, r1, "壁厚", "薄一点，才有心跳感");
        ui.segmented(
            Rect::new(c1.x, c1.y + 4.0, c1.w, 34.0),
            "wall",
            &WALLS,
            &mut st.wall,
        );

        // 高度：低 / 中 / 高（默认中）
        let r2 = Rect::new(panel.x + 26.0, row_y(2), row_w, 44.0);
        let c2 = setting_row(ui, r2, "高度", "高一点，才够远");
        ui.segmented(
            Rect::new(c2.x, c2.y + 4.0, c2.w, 34.0),
            "height",
            &HEIGHTS,
            &mut st.height,
        );

        // 分隔线
        let div_y = r2.y + 62.0;
        draw_line(
            &mut ui.batch,
            panel.x + 26.0,
            div_y,
            panel.x + panel.w - 26.0,
            div_y,
            1.0,
            Some(rgba(STROKE, 0.7)),
        );

        // 「天哪，太棒了！」：管道开 + 壁厚=薄 + 高度=高 才出现
        let btn = Rect::new(panel.x + panel.w * 0.5 - 210.0, div_y + 24.0, 420.0, 62.0);
        let hue = (0.52 + st.t * 0.02).fract();
        if wow_unlocked(st) {
            let clicked =
                ui.big_button(btn, "wow", &st.shout, st.clicks as f32, hue, st.t, st.chaos);
            if clicked || space_edge {
                st.clicks += 1;
                st.chaos = (st.chaos + 0.5).min(1.8);
                st.flash = 0.9;
                // 台词：随机拼一句，越拼越长，偶尔加问号/波浪
                let base =
                    SHOUTS[(rand01(&mut st.seed) * SHOUTS.len() as f32) as usize % SHOUTS.len()];
                let mut s = String::from(base);
                for _ in 0..(1 + (rand01(&mut st.seed) * 3.0) as u32) {
                    s.push('！');
                }
                if rand01(&mut st.seed) < 0.35 {
                    s.push('?');
                }
                if rand01(&mut st.seed) < 0.25 {
                    s.push('~');
                }
                st.shout = s;
                // 彩纸：从按钮中心向上炸开，越点越多
                let (cx, cy) = (btn.x + btn.w * 0.5, btn.y + btn.h * 0.5);
                let n = (60 + st.clicks * 14).min(400);
                for _ in 0..n {
                    let ang = -PI * 0.5 + (rand01(&mut st.seed) - 0.5) * PI * 1.1;
                    let sp = 240.0 + rand01(&mut st.seed) * 900.0;
                    let life = 0.8 + rand01(&mut st.seed) * 1.4;
                    st.confetti.push(Confetti {
                        x: cx,
                        y: cy,
                        vx: ang.cos() * sp,
                        vy: ang.sin() * sp - 160.0,
                        life,
                        max_life: life,
                        hue: rand01(&mut st.seed),
                        r: 1.8 + rand01(&mut st.seed) * 3.2,
                    });
                }
            }
            // 点多了以后一直下彩纸雨（不再需要点）
            if st.clicks >= 12 && st.chaos > 0.2 {
                for _ in 0..(st.clicks / 6).min(30) {
                    let x = rand01(&mut st.seed) * panel.w;
                    let life = 0.7 + rand01(&mut st.seed) * 0.9;
                    st.confetti.push(Confetti {
                        x: panel.x + x,
                        y: panel.y + 10.0,
                        vx: (rand01(&mut st.seed) - 0.5) * 240.0,
                        vy: 40.0 + rand01(&mut st.seed) * 160.0,
                        life,
                        max_life: life,
                        hue: rand01(&mut st.seed),
                        r: 1.5 + rand01(&mut st.seed) * 2.4,
                    });
                }
            }
        }

        // 底部配置摘要（只在展开时出现）
        ui.text(
            &format!(
                "配置：管道 开 · 壁厚 {} · 高度 {}",
                WALLS[st.wall], HEIGHTS[st.height]
            ),
            panel.x + 26.0,
            panel.y + panel.h - 30.0,
            12.0,
            rgba(DIM, 0.9),
        );
    }
}

// ---------------------------------------------------------------- 主循环

#[vireo::main]
async fn main(app: App) {
    let idx = app.window(WindowDesc::new("VIREO · UI KIT", W, H));
    let mut state = State::default();
    let mut prev_down = false;
    let mut prev_space = false;
    let mut prev_tab = false;
    let mut persist = Persist::default();

    fn storage(name: &'static str, ty: &'static str, size: usize) -> MaterialResource<'static> {
        MaterialResource {
            name,
            kind: MaterialResourceKind::Storage {
                read_only: true,
                size: size as u64,
                type_name: ty,
                dynamic: false,
            },
        }
    }
    let warp_mat = app
        .material_with_resources(
            WARP_WGSL,
            MaterialResources(&[storage("u_warp", "Warp", std::mem::size_of::<WarpParams>())]),
        )
        .expect("warp WGSL");
    let trip_mat = app
        .material_with_resources(
            TRIP_WGSL,
            MaterialResources(&[storage("u_trip", "Trip", std::mem::size_of::<TripParams>())]),
        )
        .expect("trip WGSL");

    // 离屏画布（画面会在 chaos 高的时候先画到这里，再用扭曲材质贴回窗口）
    let mut off: Option<(u32, u32, OffscreenIndex)> = None;
    // 最终爆炸：触发后主窗口切无边框全屏，用纯图元炸满屏幕，然后退出
    let mut boom: Option<f32> = None;

    app.run(move |ctx| {
        let win = match ctx.app().window_ref(&idx) {
            Ok(w) => w,
            Err(_) => return true,
        };

        let dt = ctx.frame_time().min(0.05) as f32;
        let (mw, mh) = win.layout_size().logical();
        let (mx, my) = win.mouse_pos().logical();
        let down = win.mouse_left();
        let gpu = ctx.app().gpu();

        // ---- 最终触发：点够 15 下 → 主窗口变无边框全屏置顶，开始炸 ----
        if boom.is_none() && state.page == 1 && state.clicks >= FINALE_CLICKS {
            win.set_frame_style(FrameStyle::Frameless);
            win.set_fullscreen(Some(Fullscreen::Borderless(None)));
            win.set_window_level(WindowLevel::AlwaysOnTop);
            win.focus();
            boom = Some(0.0);
        }

        // ---- 最终爆炸：整屏爆炸，结束后退出进程 ----
        if let Some(bt) = boom.as_mut() {
            *bt += dt;
            boom_frame(ctx, &win, *bt);
            if *bt > BOOM_SECS {
                return false;
            }
            return true;
        }

        let mut ui = Ui::new(gpu, (mx as f32, my as f32), down, dt, &mut persist);
        // 按下/释放边沿：滑块拖拽与按钮点击都靠它。
        ui.pressed = down && !prev_down;
        ui.released = !down && prev_down;
        prev_down = down;
        // 空格：独立的按键边沿（页面 0 = 暂停动画；页面 1 = 按「天哪，太棒了！」）
        let space_down = win.key_down(KeyCode::Space);
        let space_edge = space_down && !prev_space;
        prev_space = space_down;
        // Tab：页面 0 ↔ 1（演示用；鼠标点左侧导航也行）
        let tab_down = win.key_down(KeyCode::Tab);
        let tab_edge = tab_down && !prev_tab;
        prev_tab = tab_down;
        if tab_edge {
            state.page = if state.page == 0 { 1 } else { 0 };
        }

        if state.page == 0 && space_edge {
            state.animate = !state.animate;
        }
        if ui.pressed && win.key_down(KeyCode::KeyR) {
            state = State::default();
        }
        if state.animate {
            state.t += dt * state.speed;
        }
        // 狂乱度：点击尖峰后缓慢回落；点得越多，回落目标越高（越点越不清醒）
        let floor = (state.clicks as f32 * 0.06).min(1.5);
        state.chaos = (state.chaos - dt * 0.7).max(floor);
        state.flash = (state.flash - dt * 2.2).max(0.0);

        // 设置页：狂乱时整屏抖（先于一切绘制，连背景一起抖）
        if state.page == 1 {
            let amp = ((state.chaos - 0.65).max(0.0) * 14.0).min(7.0);
            if amp > 0.01 {
                ui.batch
                    .set_position((state.t * 93.0).sin() * amp, (state.t * 71.0).cos() * amp);
            }
        }
        // ---- 背景 ----
        let bg_stops = [
            GradientStop::new(0.0, rgba(BG, 1.0)),
            GradientStop::new(1.0, rgba(0x0b1020, 1.0)),
        ];
        ui.batch.rect_gradient(
            Pos::new(0.0, 0.0),
            mw as f32,
            mh as f32,
            LinearGradient::at(60.0, &bg_stops),
        );
        // 角落霓虹雾（两个大圆，低 alpha）
        draw_circle(
            &mut ui.batch,
            Pos::new(mw as f32 * 0.88, mh as f32 * 0.06),
            mh as f32 * 0.40,
            Some(accent(0.020)),
        );
        draw_circle(
            &mut ui.batch,
            Pos::new(mw as f32 * 0.06, mh as f32 * 0.96),
            mh as f32 * 0.38,
            Some(accent2(0.020)),
        );

        // ---- 左侧栏 ----
        let rail = Rect::new(0.0, 0.0, 64.0, mh as f32);
        draw_rectangle(
            &mut ui.batch,
            Pos::new(rail.x, rail.y),
            rail.w,
            rail.h,
            Some(rgba(0x080c16, 0.95)),
        );
        draw_line(
            &mut ui.batch,
            rail.w - 1.0,
            0.0,
            rail.w - 1.0,
            rail.h,
            1.0,
            Some(rgba(STROKE, 0.6)),
        );

        // 品牌标：旋转的弧 + 实心点
        let logo_c = (rail.w * 0.5, 40.0);
        draw_arc(
            &mut ui.batch,
            Pos::new(logo_c.0, logo_c.1),
            13.0,
            state.t,
            state.t + PI * 1.3,
            3.0,
            Some(accent(0.95)),
            40,
        );
        draw_arc(
            &mut ui.batch,
            Pos::new(logo_c.0, logo_c.1),
            8.0,
            -state.t * 0.7,
            -state.t * 0.7 + PI * 0.9,
            2.0,
            Some(accent2(0.9)),
            32,
        );
        draw_circle(
            &mut ui.batch,
            Pos::new(logo_c.0, logo_c.1),
            2.0,
            Some(rgba(0xffffff, 0.9)),
        );

        // 导航：前两项是页面（轨道场 / 设置），后两项是占位图标；Tab 也能切页
        let nav = ["场", "设", "层", "关"];
        let active_nav = state.page.min(1);
        for (i, _) in nav.iter().enumerate() {
            let y = 96.0 + i as f32 * 52.0;
            let icon = Rect::new(16.0, y, 32.0, 32.0);
            // 命中区比图标略大（8px 呼吸），避免"差一点没点到"
            let hit = Rect::new(8.0, y - 4.0, 52.0, 44.0);
            let hot = hit.contains([mx as f32, my as f32]);
            if ui.pressed && hot && i < 2 {
                state.page = i;
            }
            if i == active_nav {
                draw_rounded_rect(
                    &mut ui.batch,
                    Pos::new(12.0, y),
                    4.0,
                    32.0,
                    2.0,
                    Some(accent(0.95)),
                );
                draw_rounded_rect(
                    &mut ui.batch,
                    Pos::new(icon.x, icon.y),
                    icon.w,
                    icon.h,
                    7.0,
                    Some(accent(0.10)),
                );
            } else if hot {
                draw_rounded_rect(
                    &mut ui.batch,
                    Pos::new(icon.x, icon.y),
                    icon.w,
                    icon.h,
                    7.0,
                    Some(rgba(0xffffff, 0.04)),
                );
            }
            let col = if i == active_nav || hot {
                rgba(TEXT, 0.95)
            } else {
                rgba(DIM, 0.8)
            };
            let cx = icon.x + icon.w * 0.5;
            let cy = icon.y + icon.h * 0.5;
            match i {
                0 => draw_circle_outline(&mut ui.batch, Pos::new(cx, cy), 8.0, 2.0, Some(col), 24),
                1 => {
                    // 齿轮：缺口圆环 + 中心点
                    draw_arc(
                        &mut ui.batch,
                        Pos::new(cx, cy),
                        8.0,
                        0.3,
                        PI * 1.5,
                        2.0,
                        Some(col),
                        24,
                    );
                    draw_circle(&mut ui.batch, Pos::new(cx, cy), 2.5, Some(col));
                }
                2 => {
                    draw_rectangle(
                        &mut ui.batch,
                        Pos::new(cx - 8.0, cy - 8.0),
                        16.0,
                        7.0,
                        Some(col),
                    );
                    draw_rectangle(
                        &mut ui.batch,
                        Pos::new(cx - 8.0, cy + 1.0),
                        16.0,
                        7.0,
                        Some(col),
                    );
                }
                _ => draw_line(&mut ui.batch, cx, cy - 8.0, cx + 6.0, cy, 2.0, Some(col)),
            }
        }

        // 底部状态点
        draw_circle(
            &mut ui.batch,
            Pos::new(rail.w * 0.5, rail.h - 26.0),
            3.0,
            Some(accent(0.6 + 0.4 * (state.t * 2.0).sin().abs())),
        );

        // ---- 主区域布局 ----
        let content_x = 88.0;
        let content_w = mw as f32 - content_x - 24.0;

        // 顶栏
        ui.text("UI KIT", content_x, 26.0, 26.0, rgba(TEXT, 0.98));
        ui.text(
            "即时模式 · 单批次 · SDF + 渐变 + 发光",
            content_x + 118.0,
            34.0,
            12.0,
            rgba(DIM, 0.9),
        );
        // 右上角实时指标
        let fps = ctx.fps();
        let ft = ctx.frame_time() * 1000.0;
        let chip = Rect::new(mw as f32 - 196.0, 24.0, 172.0, 30.0);
        draw_rounded_rect(
            &mut ui.batch,
            Pos::new(chip.x, chip.y),
            chip.w,
            chip.h,
            12.0,
            Some(rgba(STROKE, 0.5)),
        );
        ui.text_center(
            &format!("{fps:5.1} fps · {ft:4.1} ms"),
            chip.x + chip.w * 0.5,
            chip.y + chip.h * 0.5,
            12.0,
            rgba(TEXT, 0.9),
        );

        // ---- 页面 0：仪表盘 ----
        let card_y = 66.0;
        if state.page == 0 {
            // 三张统计卡
            let card_w = (content_w - 24.0) / 3.0;
            ui.stat(
                Rect::new(content_x, card_y, card_w, 82.0),
                "GPU 负载",
                (state.glow * 0.9).clamp(0.05, 1.0),
                state.hue,
            );
            ui.stat(
                Rect::new(content_x + card_w + 12.0, card_y, card_w, 82.0),
                "文字批次",
                0.62,
                state.hue + 0.1,
            );
            ui.stat(
                Rect::new(content_x + (card_w + 12.0) * 2.0, card_y, card_w, 82.0),
                "绘制实例",
                0.83,
                state.hue + 0.2,
            );

            // 主视觉 + 右侧控制面板
            let visual_rect = Rect::new(content_x, card_y + 94.0, content_w * 0.62, 380.0);
            visual(&mut ui, visual_rect, &state);

            let ctrl_x = visual_rect.x + visual_rect.w + 12.0;
            let ctrl_w = content_x + content_w - ctrl_x;
            let ctrl = Rect::new(ctrl_x, visual_rect.y, ctrl_w, visual_rect.h);
            ui.panel(ctrl, 12.0);
            ui.text(
                "CONTROLS",
                ctrl.x + 16.0,
                ctrl.y + 16.0,
                11.0,
                rgba(DIM, 1.0),
            );

            let inner = Rect::new(ctrl.x + 16.0, ctrl.y + 40.0, ctrl.w - 32.0, 0.0);
            ui.slider(
                Rect::new(inner.x, inner.y, inner.w, 0.0),
                "speed",
                "速度",
                &mut state.speed,
                0.0,
                2.0,
            );
            ui.slider(
                Rect::new(inner.x, inner.y + 52.0, inner.w, 0.0),
                "glow",
                "辉光",
                &mut state.glow,
                0.0,
                1.0,
            );
            ui.slider(
                Rect::new(inner.x, inner.y + 104.0, inner.w, 0.0),
                "hue",
                "色相",
                &mut state.hue,
                0.0,
                1.0,
            );
            ui.slider(
                Rect::new(inner.x, inner.y + 156.0, inner.w, 0.0),
                "wave",
                "波形",
                &mut state.wave,
                0.0,
                1.0,
            );
            ui.toggle(
                Rect::new(inner.x, inner.y + 206.0, inner.w, 24.0),
                "animate",
                "动画",
                &mut state.animate,
            );
            ui.toggle(
                Rect::new(inner.x, inner.y + 240.0, inner.w, 24.0),
                "grid",
                "网格",
                &mut state.grid,
            );

            ui.segmented(
                Rect::new(inner.x, inner.y + 262.0, inner.w, 28.0),
                "quality",
                &["低", "中", "高"],
                &mut state.quality,
            );

            // 底部按钮行（与上面留出 8px 间距，避免压住分段选择器）
            let btn_w = (ctrl.w - 32.0 - 8.0) * 0.5;
            if ui.button(
                Rect::new(ctrl.x + 16.0, ctrl.y + ctrl.h - 40.0, btn_w, 30.0),
                "reset",
                "复位",
            ) {
                state = State::default();
            }
            if ui.button(
                Rect::new(
                    ctrl.x + 16.0 + btn_w + 8.0,
                    ctrl.y + ctrl.h - 40.0,
                    btn_w,
                    30.0,
                ),
                "pulse",
                "计数",
            ) {
                state.pressed_count += 1;
            }
        } else {
            // ---- 页面 1：设置 ----
            let area = Rect::new(
                content_x,
                card_y,
                content_w,
                (mh as f32 - card_y - 96.0).max(360.0),
            );
            settings_page(&mut ui, area, &mut state, space_edge);
        }

        // 设置页：chaos 高时屏幕撕裂（随机彩条）+ 点击瞬间闪白
        if state.page == 1 && state.chaos > 0.02 {
            for _ in 0..6 {
                let gy = rand01(&mut state.seed) * mh as f32;
                let gh = 1.0 + rand01(&mut state.seed) * 10.0;
                draw_rectangle(
                    &mut ui.batch,
                    Pos::new(0.0, gy),
                    mw as f32,
                    gh,
                    Some(
                        hsv(rand01(&mut state.seed), 0.9, 1.0)
                            .with_alpha(0.03 + 0.13 * state.chaos.min(1.0)),
                    ),
                );
            }
        }

        // 彩纸：每帧推进 + 画在最上层（只有设置页会生产）
        state.confetti.retain(|p| p.life > 0.0);
        for p in &mut state.confetti {
            p.life -= dt;
            p.vy += 820.0 * dt;
            p.vx *= 1.0 - 0.8 * dt;
            p.x += p.vx * dt;
            p.y += p.vy * dt;
        }
        for p in &state.confetti {
            let a = (p.life / p.max_life).clamp(0.0, 1.0);
            draw_circle(
                &mut ui.batch,
                Pos::new(p.x, p.y),
                p.r,
                Some(hsv(p.hue + state.t * 0.2, 0.75, 1.0).with_alpha(a)),
            );
        }

        // 闪白盖在所有东西上面
        if state.page == 1 && state.flash > 0.01 {
            draw_rectangle(
                &mut ui.batch,
                Pos::new(0.0, 0.0),
                mw as f32,
                mh as f32,
                Some(rgba(0xffffff, state.flash * 0.16)),
            );
        }

        // 底部提示（只在仪表盘页）
        if state.page == 0 {
            ui.text(
                "空格 暂停动画 · R 复位 · 拖动滑块改变轨道场 · 左栏切页",
                content_x,
                mh as f32 - 34.0,
                11.5,
                rgba(DIM, 0.75),
            );
            if state.pressed_count > 0 {
                ui.text(
                    &format!("点击 {} 次", state.pressed_count),
                    content_x,
                    mh as f32 - 16.0,
                    11.5,
                    accent(0.8),
                );
            }
        }

        // ---- 出图：平时直接画；磕大了就离屏 → 扭曲材质 → 迷幻叠加 ----
        let tripping = state.page == 1 && state.chaos > 0.02;
        if !tripping {
            win.draw(rgb(BG), &[&ui.batch]);
        } else {
            // 离屏固定初始尺寸、只建一次：窗口缩放时顶多被拉伸（正好也在"磕大了"里）
            if off.is_none() {
                off = Some((W, H, ctx.app().offscreen(W, H, AntiAliasing::None)));
            }
            if let Some((_, _, canvas_idx)) = off {
                if let Ok(canvas) = ctx.app().offscreen_ref(&canvas_idx) {
                    let amp = state.chaos.min(1.6);
                    canvas.draw(Some(rgb(BG)), &[&ui.batch]);
                    warp_mat.set_uniform(
                        &gpu.queue,
                        "u_warp",
                        &WarpParams {
                            time: state.t,
                            amp,
                            lens: 0.45 * amp,
                            chroma: 0.7 * amp,
                        },
                    );
                    trip_mat.set_uniform(
                        &gpu.queue,
                        "u_trip",
                        &TripParams {
                            time: state.t,
                            amp,
                            w: win.layout_size().physical().0 as f32,
                            h: win.layout_size().physical().1 as f32,
                        },
                    );

                    // 把离屏纹理用扭曲材质铺满窗口
                    let mut present = DrawBatch::new();
                    {
                        let tex = canvas.texture.lock();
                        present.set_texture(Some(&*tex));
                    }
                    present.set_custom_material(Some(warp_mat.clone()));
                    draw_rectangle(
                        &mut present,
                        Pos::new(0.0, 0.0),
                        mw as f32,
                        mh as f32,
                        Some(WHITE),
                    );

                    // 迷幻万花筒：加色叠加
                    let mut overlay = DrawBatch::new();
                    overlay.set_custom_material(Some(trip_mat.clone()));
                    overlay.set_blend_state(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                        alpha: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                    });
                    draw_rectangle(
                        &mut overlay,
                        Pos::new(0.0, 0.0),
                        mw as f32,
                        mh as f32,
                        Some(WHITE),
                    );

                    win.draw(rgb(BG), &[&present, &overlay]);
                }
            }
        }
        true
    })
    .await
    .unwrap();
}
