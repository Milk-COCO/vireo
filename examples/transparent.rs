//! **透明窗口**：client 区域的 alpha 参与桌面合成，整块内容像贴在桌面上的玻璃卡片。
//!
//! 跑法：`cargo run --release --example transparent`
//!
//! 关键点：
//!
//! - `WindowDesc::transparent(true)` —— **建窗时**就要设。surface 的合成 alpha 模式
//!   在创建时确定；运行时 `set_transparent` 只切窗口标志，救不回不透明的 surface。
//! - **清屏色必须是预乘 alpha**：`Color::new(r*a, g*a, b*a, a)`。引擎的形状/文字混合
//!   产物就是预乘的，清屏也按预乘给，半透明区域才不会偏亮。
//! - `FrameStyle::Frameless` 去掉了系统标题栏，所以自己画关闭按钮、按住上部调用
//!   `drag_window()` 移动窗口。
//!
//! 透明能不能真的生效取决于后端：surface 必须提供预乘/后乘/继承合成模式。
//!
//! - **Windows（推荐 DX12 + DirectComposition）**：普通 HWND 的 DX12 surface 在 wgpu
//!   里只有 `Opaque`，透明会被 DWM 忽略；改用组合交换链即可（wgpu 内部建 DComp visual）：
//!
//!   ```text
//!   WGPU_BACKEND=dx12 WGPU_DX12_PRESENTATION_SYSTEM=visual \
//!       cargo run --release --example transparent
//!   ```
//!
//!   或代码里 `#[vireo::main(descriptor = …)]` 把 `Dx12SwapchainKind::DxgiFromVisual`
//!   设进 `backend_options.dx12.presentation_system`（见 `WindowDesc::transparent` 文档）。
//!   该路径下 RenderDoc 抓不到帧，这是组合交换链的已知限制。
//! - **Vulkan**：取决于驱动的 `supportedCompositeAlpha`；有些驱动只给
//!   `Opaque`/`Inherit`，这时窗口按不透明显示。
//! - 两种情况下 vireo 都会在无法合成 alpha 时打一条 warn（不会静默半死）。
//!
//! 操作：
//! - `H`：切换点击穿透（`set_cursor_hittest`）
//! - `O`：整窗不透明度循环 100% → 75% → 50%
//! - 拖卡片上部：移动窗口；点右上角 ✕：关闭

use vireo::prelude::*;

const W: u32 = 460;
const H: u32 = 300;

fn rgb(hex: u32) -> Color {
    let c = |v: u32| {
        let s = (v & 0xff) as f32 / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    Color::new(c(hex >> 16), c(hex >> 8), c(hex), 1.0)
}

fn rgba(hex: u32, a: f32) -> Color {
    rgb(hex).with_alpha(a)
}

#[vireo::main]
async fn main(app: App) {
    // 初始化日志：本机后端不支持透明合成时会打 warn（`RUST_LOG=warn` 才可见）
    vireo::init_logger();
    let idx = app.window(
        WindowDesc::new("透明窗口", W, H)
            .transparent(true)
            .frame_style(FrameStyle::Frameless),
    );

    let mut hit_test = true;
    let mut opacity: f64 = 1.0;
    let mut prev_down = false;
    let mut prev_h = false;
    let mut prev_o = false;

    app.run(move |ctx| {
        let win = match ctx.app().window_ref(&idx) {
            Ok(w) => w,
            Err(_) => return true,
        };

        let (mw, mh) = win.layout_size().logical();
        let (mx, my) = win.mouse_pos().logical();
        let down = win.mouse_left();
        let pressed = down && !prev_down;
        prev_down = down;

        // ---- 键盘（边沿）----
        let h = win.key_down(KeyCode::KeyH);
        if h && !prev_h {
            hit_test = !hit_test;
            let _ = win.set_cursor_hittest(hit_test);
        }
        prev_h = h;
        let o = win.key_down(KeyCode::KeyO);
        if o && !prev_o {
            opacity = match opacity {
                1.0 => 0.75,
                0.75 => 0.5,
                _ => 1.0,
            };
            win.set_opacity(opacity);
        }
        prev_o = o;

        // ---- 布局 ----
        let card = Rect::new(14.0, 14.0, mw as f32 - 28.0, mh as f32 - 28.0);
        let bar = Rect::new(card.x, card.y, card.w, 46.0);
        let close = Rect::new(card.right() - 38.0, card.y + 10.0, 26.0, 26.0);

        // ---- 交互：拖动 / 关闭 ----
        if pressed {
            if close.contains([mx as f32, my as f32]) {
                win.close();
                return true;
            }
            if bar.contains([mx as f32, my as f32]) {
                let _ = win.drag_window();
            }
        }

        // ---- 绘制 ----
        let mut b = DrawBatch::new();

        // 卡片外阴影：几层同形低 alpha（SDF，天然带抗锯齿边缘）
        for k in (0..5).rev() {
            let f = k as f32 / 4.0;
            draw_rounded_rect(
                &mut b,
                Pos::new(card.x - 8.0 * f, card.y - 8.0 * f + 3.0),
                card.w + 16.0 * f,
                card.h + 16.0 * f,
                20.0 + 6.0 * f,
                Some(Color::new(0.0, 0.0, 0.0, 0.05)),
            );
        }
        // 玻璃卡片：垂直渐变，alpha < 1 才能看见桌面透上来
        let stops = [
            GradientStop::new(0.0, rgba(0x1b2440, 0.94)),
            GradientStop::new(1.0, rgba(0x0d1220, 0.86)),
        ];
        b.rounded_rect_gradient(
            Pos::new(card.x, card.y),
            card.w,
            card.h,
            18.0,
            LinearGradient::vertical(&stops),
        );
        draw_rounded_rect_outline(
            &mut b,
            Pos::new(card.x, card.y),
            card.w,
            card.h,
            18.0,
            1.0,
            Some(rgba(0x8b9bd0, 0.35)),
            10,
        );
        // 顶部高光
        draw_rounded_rect(
            &mut b,
            Pos::new(card.x + 10.0, card.y + 1.0),
            card.w - 20.0,
            1.0,
            0.5,
            Some(rgba(0xffffff, 0.10)),
        );

        draw_text(
            &mut b.texts,
            "透明窗口",
            Pos::new(card.x + 20.0, card.y + 14.0),
            TextDef::default().font_size(16.0).with_weight(Weight::BOLD),
            TextOverride::from_color(rgba(0xe9f0ff, 0.98)),
        );
        draw_text(
            &mut b.texts,
            "client 区域 alpha 参与桌面合成",
            Pos::new(card.x + 20.0, card.y + 36.0),
            TextDef::default().font_size(11.0),
            TextOverride::from_color(rgba(0x7d8aa8, 0.95)),
        );

        // 关闭按钮
        let hover_close = close.contains([mx as f32, my as f32]);
        draw_circle(
            &mut b,
            Pos::new(close.x + close.w * 0.5, close.y + close.h * 0.5),
            13.0,
            Some(rgba(0xff5b6e, if hover_close { 0.85 } else { 0.35 })),
        );
        for (sx, sy, ex, ey) in [(-4.0, -4.0, 4.0, 4.0), (4.0, -4.0, -4.0, 4.0)] {
            draw_line(
                &mut b,
                close.x + close.w * 0.5 + sx,
                close.y + close.h * 0.5 + sy,
                close.x + close.w * 0.5 + ex,
                close.y + close.h * 0.5 + ey,
                1.6,
                Some(rgba(0x0b0f1a, 0.95)),
            );
        }

        // 中间：一圈透明渐变，用来看 alpha 叠加是否正确
        let cx = card.x + card.w * 0.5;
        let cy = card.y + 122.0;
        for k in (0..6).rev() {
            let f = k as f32 / 5.0;
            draw_circle(
                &mut b,
                Pos::new(cx, cy),
                34.0 + f * 26.0,
                Some(rgba(0x4de2ff, 0.03 + 0.02 * f)),
            );
        }
        draw_circle(&mut b, Pos::new(cx, cy), 30.0, Some(rgba(0x4de2ff, 0.18)));
        draw_circle_outline(
            &mut b,
            Pos::new(cx, cy),
            30.0,
            2.0,
            Some(rgba(0xa06bff, 0.9)),
            48,
        );
        b.circle_gradient(
            Pos::new(cx, cy),
            16.0,
            LinearGradient::vertical(&[
                GradientStop::new(0.0, rgba(0xffffff, 0.85)),
                GradientStop::new(1.0, rgba(0x4de2ff, 0.55)),
            ]),
        );

        // 提示行
        let row_y = card.bottom() - 62.0;
        draw_text(
            &mut b.texts,
            &format!("H  点击穿透：{}", if hit_test { "关" } else { "开" }),
            Pos::new(card.x + 20.0, row_y),
            TextDef::default().font_size(12.0),
            TextOverride::from_color(rgba(0x8ee9ff, 0.95)),
        );
        draw_text(
            &mut b.texts,
            &format!("O  整窗不透明度：{:.0}%", opacity * 100.0),
            Pos::new(card.x + 20.0, row_y + 20.0),
            TextDef::default().font_size(12.0),
            TextOverride::from_color(rgba(0x8ee9ff, 0.95)),
        );
        draw_text(
            &mut b.texts,
            "拖上部移动窗口 · 点 ✕ 关闭",
            Pos::new(card.x + 20.0, row_y + 40.0),
            TextDef::default().font_size(11.0),
            TextOverride::from_color(rgba(0x7d8aa8, 0.9)),
        );

        // 清屏：完全透明（预乘模式下 (0,0,0,0) 就是"什么都没有"）
        win.draw(Color::new(0.0, 0.0, 0.0, 0.0), &[&b]);
        true
    })
    .await
    .unwrap();
}
