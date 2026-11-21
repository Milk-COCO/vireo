//! **纹理过滤与 mip**：同一张高频贴图，四种采样设置并排对照。
//!
//! - `Nearest`（像素风）：保持硬边，缩到个位数像素时跳采样、闪得最明显；
//! - `Linear`（无 mip）：基级双线性，缩到很小只剩噪声/摩尔纹；
//! - `Box mip`（引擎生成）：`TextureOptions { mipmaps: MipmapPolicy::Box }`；
//! - `Box mip`（调用方整链）：`MipmapPolicy::Box.generate` 自己算链 +
//!   `Texture::from_rgba_mips` 逐级上传 —— 引擎只校验与上传，不生成。
//!
//! 每列上方是固定尺寸阶梯（96 / 48 / 16 / 6px），下方一块在 **2..512px**（贴图 1:1）
//! 之间扫描。铺到超过列宽时按列裁切（`Area::rect` 掩码），四列看到的是同一块 1:1 画面，
//! 所以扫到顶端时四列应该完全一致 —— 这正是「mip 只在缩小时起作用」的锚点。
//!
//! 窗口**不设** `dpi_override`：LOD 按物理像素计算，高 DPI 屏上同一逻辑尺寸覆盖更多
//! 物理像素、会取更高分辨率的 mip 级，看起来更清晰。
//!
//! ```bash
//! cargo run --release --example texture_filter
//! ```

use vireo::prelude::*;

const N: u32 = 512;
const WIN_W: u32 = 1000;
const WIN_H: u32 = 760;
const COL_W: f32 = 236.0;
const MARGIN_X: f32 = 24.0;
/// 固定尺寸阶梯：从「接近 1:1」一路缩到个位数像素。
const LADDER: [f32; 4] = [96.0, 48.0, 16.0, 6.0];
/// 扫描块的左上角 y 与扫描上限（= 贴图 1:1）。
const SWEEP_Y: f32 = 336.0;
const SWEEP_MAX: f32 = N as f32;

/// 512×512 高频图案：1px 棋盘 + 同心环 + 斜条纹（缩到很小才有 mip 能救）。
fn fine_pattern(w: u32, h: u32) -> Vec<u8> {
    let mut px = vec![0u8; (w * h * 4) as usize];
    let (cx, cy) = (w as f32 * 0.5, h as f32 * 0.5);
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            let check = (x ^ y) & 1 == 0;
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let ring = ((dx * dx + dy * dy).sqrt() * 0.12).sin() > 0.0;
            let stripe = (x + y) % 16 < 8;
            let (r, g, b) = if check {
                if ring { (240, 200, 40) } else { (230, 70, 60) }
            } else if stripe {
                (40, 90, 180)
            } else {
                (30, 30, 40)
            };
            px[i] = r;
            px[i + 1] = g;
            px[i + 2] = b;
            px[i + 3] = 255;
        }
    }
    px
}

#[vireo::main]
async fn main() {
    let px = fine_pattern(N, N);
    let gpu = &app.gpu;

    // 1) 像素风：Nearest 放大/缩小。
    let mut nearest = Texture::from_rgba(N, N, &px, gpu);
    nearest.set_sampler(gpu, &SamplerOptions::PIXEL_ART);

    // 2) 三线性采样，但纹理只有基级 —— 没有 mip 可用。
    let mut linear = Texture::from_rgba(N, N, &px, gpu);
    linear.set_sampler(gpu, &SamplerOptions::TRILINEAR);

    // 3) 引擎按 Box 策略生成 mip 链（sRGB 线性光强 + alpha 预乘）。
    let mut engine_mips = Texture::from_rgba_with_options(
        N,
        N,
        &px,
        gpu,
        &TextureOptions {
            mipmaps: MipmapPolicy::Box,
        },
    );
    engine_mips.set_sampler(gpu, &SamplerOptions::TRILINEAR);

    // 4) 调用方自己算链、自己给整链：引擎只校验尺寸并逐级上传。
    let chain = MipmapPolicy::Box.generate(N, N, &px);
    let mut levels: Vec<&[u8]> = Vec::with_capacity(1 + chain.len());
    levels.push(px.as_slice());
    for level in &chain {
        levels.push(level.as_slice());
    }
    let mut caller_mips = Texture::from_rgba_mips(N, N, &levels, gpu);
    caller_mips.set_sampler(gpu, &SamplerOptions::TRILINEAR);

    let idx = app.window(WindowDesc::new("纹理过滤与 mip", WIN_W, WIN_H));

    let mut elapsed = 0.0f32;
    app.run(move |ctx| {
        let win = match ctx.app().window_ref(&idx) {
            Ok(v) => v,
            Err(_) => return false,
        };
        elapsed += ctx.frame_time() as f32;

        let cols: [(&Texture, &str); 4] = [
            (&nearest, "Nearest（像素风）"),
            (&linear, "Linear（无 mip）"),
            (&engine_mips, "Box mip（引擎生成）"),
            (&caller_mips, "Box mip（调用方整链）"),
        ];
        // 2..512px 之间来回扫；铺过列宽后被列掩码裁掉，四列看到的是同一块 1:1 画面。
        let sweep = 2.0 + (SWEEP_MAX - 2.0) * (0.5 - 0.5 * (elapsed * 0.7).cos());

        let mut ui = DrawBatch::new();
        draw_text(
            &mut ui.texts,
            "mip / 过滤对照：2px → 512px（1:1）全程扫描",
            Pos::new(MARGIN_X, 14.0),
            TextDef::default().font_size(16.0),
            TextOverride::from_color(Color::new(0.80, 0.85, 0.95, 1.0)),
        );

        for (ci, (tex, label)) in cols.iter().enumerate() {
            let x = MARGIN_X + ci as f32 * COL_W;
            draw_text(
                &mut ui.texts,
                label,
                Pos::new(x, 46.0),
                TextDef::default().font_size(13.0),
                TextOverride::from_color(Color::new(0.75, 0.78, 0.88, 1.0)),
            );
            ui.set_texture(Some(tex));

            for (ri, size) in LADDER.iter().enumerate() {
                let y = 76.0 + ri as f32 * 72.0;
                draw_rectangle(&mut ui, Pos::new(x, y), *size, *size, Some(WHITE));
                draw_text(
                    &mut ui.texts,
                    &format!("{}px", *size as u32),
                    Pos::new(x + size + 8.0, y + size * 0.5 - 8.0),
                    TextDef::default().font_size(12.0),
                    TextOverride::from_color(Color::new(0.50, 0.52, 0.60, 1.0)),
                );
            }

            draw_text(
                &mut ui.texts,
                &format!("{sweep:.0}px（扫描，{SWEEP_MAX:.0} = 1:1）"),
                Pos::new(x, SWEEP_Y - 20.0),
                TextDef::default().font_size(12.0),
                TextOverride::from_color(Color::new(0.50, 0.52, 0.60, 1.0)),
            );
        }

        // 扫描块各自独立成 batch：超过列宽时用列掩码裁切（否则四块会互相覆盖）。
        let mut sweeps: Vec<DrawBatch> = Vec::with_capacity(cols.len());
        for (ci, (tex, _)) in cols.iter().enumerate() {
            let x = MARGIN_X + ci as f32 * COL_W;
            let mut sb = DrawBatch::new();
            sb.set_texture(Some(tex));
            sb.area_include = Some(Area::rect(Rect::new(x, SWEEP_Y, COL_W, SWEEP_MAX)));
            draw_rectangle(&mut sb, Pos::new(x, SWEEP_Y), sweep, sweep, Some(WHITE));
            sweeps.push(sb);
        }

        let mut batches: Vec<&DrawBatch> = Vec::with_capacity(1 + sweeps.len());
        batches.push(&ui);
        for sb in &sweeps {
            batches.push(sb);
        }
        win.draw(Color::new(0.07, 0.07, 0.10, 1.0), &batches);
        true
    })
    .await
    .unwrap();
}
