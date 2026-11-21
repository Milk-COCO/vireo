//! 纹理：可从文件加载，也可作为离屏渲染目标。

use crate::gpu::GpuContext;

/// 纹理——可从文件/RGBA 加载，也可创建为离屏渲染目标。
///
/// 贴图用 `draw_texture()`；离屏用 `target()` 获取 `RenderTarget`。
///
/// mip 链在**创建时**按 [`TextureOptions::mipmaps`] 决定并生成（见 [`MipmapPolicy`]），
/// 创建后级数不可变（wgpu 不支持追加）。逐级上传入口是
/// [`Texture::from_rgba_with_options`]。
pub struct Texture {
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub bind_group: wgpu::BindGroup,
    pub width: u32,
    pub height: u32,
    /// 创建时格式。离屏画布据此检测 `GpuContext::surface_format` 漂移
    /// （GLES 首帧由默认 sRGB 翻为线性格式）并重建目标纹理。
    pub format: wgpu::TextureFormat,
    /// 这张图是不是 [`Texture::placeholder`] 生成的棋盘占位图。
    pub(crate) placeholder: bool,
    /// mip 级数（含基级）；`1` = 无 mip。
    mip_levels: u32,
}

impl Texture {
    // ---- 离屏渲染目标构造 ----

    /// 创建可渲染的纹理（离屏渲染目标）。
    pub fn new(
        device: &wgpu::Device,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
        bg_layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
    ) -> Self {
        assert!(
            width > 0 && height > 0,
            "Texture dimensions must be non-zero, got {}x{}",
            width,
            height
        );
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("vireo texture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("texture bind group"),
            layout: bg_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });
        Self {
            texture,
            view,
            bind_group,
            width,
            height,
            format,
            placeholder: false,
            mip_levels: 1,
        }
    }

    /// 用现成的 wgpu 对象包装一张纹理（compute / 自建 pass / 外部管线产出）。
    ///
    /// 宽高与 mip 级数从 `texture` 自身读取；`bind_group` 需按
    /// `gpu.texture_bind_group_layout` 建好（采样器槽在 binding 1）。这是外部构造
    /// `Texture` 的**唯一**方式 —— 结构体字段仍可读，但不再允许字面量构造
    /// （避免漏掉内部标记）。外部纹理的 mip 链由调用方自己准备，引擎不替你生成。
    pub fn wrap(
        texture: wgpu::Texture,
        view: wgpu::TextureView,
        bind_group: wgpu::BindGroup,
        format: wgpu::TextureFormat,
    ) -> Self {
        let size = texture.size();
        let mip_levels = texture.mip_level_count();
        Self {
            texture,
            view,
            bind_group,
            width: size.width,
            height: size.height,
            format,
            placeholder: false,
            mip_levels,
        }
    }

    /// 获取 RenderTarget 用于离屏渲染。
    pub fn target(&self) -> crate::render::RenderTarget {
        crate::render::RenderTarget::from_texture_view(self.view.clone())
    }

    /// 这张纹理是不是 [`Texture::placeholder`] 生成的棋盘占位图。
    ///
    /// `from_file` / `from_bytes` 失败会返回 `Err`（不再静默变占位图）；占位图只由
    /// 调用方**显式**要求（`Texture::placeholder` / `App::load_texture_or_placeholder`）
    /// 时产生。本方法用来在调试/断言里确认没有把占位图当成真图用。
    pub fn is_placeholder(&self) -> bool {
        self.placeholder
    }

    /// mip 级数（含基级）。`1` = 无 mip。
    ///
    /// 创建后不可变：wgpu 不支持给已有纹理追加级数，要换级数只能重建
    /// （见 [`TextureOptions::mipmaps`]）。
    pub fn mip_levels(&self) -> u32 {
        self.mip_levels
    }

    // ---- 从文件/RGBA 加载 ----

    /// 从文件加载纹理（自动识别 png/jpg/bmp）。
    ///
    /// 读文件或解码失败返回 [`VireoError`]；要"失败也能画"的行为用
    /// [`App::load_texture_or_placeholder`](crate::App::load_texture_or_placeholder)
    /// 或显式 [`Texture::placeholder`]。
    ///
    /// 不生成 mip；要 mip 用 [`Texture::from_file_with_options`]。
    pub fn from_file(
        path: impl AsRef<std::path::Path>,
        gpu: &GpuContext,
    ) -> Result<Self, crate::error::VireoError> {
        Self::from_file_with_options(path, gpu, &TextureOptions::default())
    }

    /// 从文件加载纹理，并按 `opts.mipmaps` 生成 mip 链。
    ///
    /// 读文件/解码失败返回 [`VireoError`]，语义与 [`Texture::from_file`] 一致。
    pub fn from_file_with_options(
        path: impl AsRef<std::path::Path>,
        gpu: &GpuContext,
        opts: &TextureOptions,
    ) -> Result<Self, crate::error::VireoError> {
        let data = std::fs::read(path.as_ref()).map_err(|e| {
            crate::error::VireoError::Other(format!("read {}: {e}", path.as_ref().display()))
        })?;
        Self::from_bytes_with_options(&data, gpu, opts)
    }

    /// 从内存字节加载纹理（自动识别 png/jpg/bmp）；解码失败返回 [`VireoError`]。
    ///
    /// 不生成 mip；要 mip 用 [`Texture::from_bytes_with_options`]。
    pub fn from_bytes(data: &[u8], gpu: &GpuContext) -> Result<Self, crate::error::VireoError> {
        Self::from_bytes_with_options(data, gpu, &TextureOptions::default())
    }

    /// 从内存字节加载纹理，并按 `opts.mipmaps` 生成 mip 链。
    pub fn from_bytes_with_options(
        data: &[u8],
        gpu: &GpuContext,
        opts: &TextureOptions,
    ) -> Result<Self, crate::error::VireoError> {
        let img = Self::decode_bytes(data)?;
        Ok(Self::from_rgba_with_options(
            img.width, img.height, &img.rgba, gpu, opts,
        ))
    }

    /// 只解码出像素、不建纹理：给**自定义 mip 算法**用（引擎的
    /// [`MipmapPolicy`] 覆盖不了时，自己算链再喂 [`Texture::from_rgba_mips`]）。
    pub fn decode_file(
        path: impl AsRef<std::path::Path>,
    ) -> Result<DecodedImage, crate::error::VireoError> {
        let data = std::fs::read(path.as_ref()).map_err(|e| {
            crate::error::VireoError::Other(format!("read {}: {e}", path.as_ref().display()))
        })?;
        Self::decode_bytes(&data)
    }

    /// 只解码出像素、不建纹理（自动识别 png/jpg/bmp）。
    pub fn decode_bytes(data: &[u8]) -> Result<DecodedImage, crate::error::VireoError> {
        let img = image::load_from_memory(data).map_err(|e| {
            crate::error::VireoError::Other(format!("decode image ({} bytes): {e}", data.len()))
        })?;
        let rgba = img.to_rgba8();
        Ok(DecodedImage {
            width: rgba.width(),
            height: rgba.height(),
            rgba: rgba.into_raw(),
        })
    }

    /// 棋盘占位纹理（ffcc00/6699ff 8×8）。
    ///
    /// 加载失败但应用仍需继续画时**显式**用它 —— 不再有"静默变占位图"的路径。
    pub fn placeholder(gpu: &GpuContext) -> Self {
        create_missing_checker(gpu)
    }

    /// 从 RGBA 像素数据创建纹理（不生成 mip）。
    ///
    /// 宽高为 0 或数据不足属于**调用方编程错误**，直接 `assert!`（不是静默占位）。
    pub fn from_rgba(width: u32, height: u32, pixels: &[u8], gpu: &GpuContext) -> Self {
        Self::from_rgba_with_options(width, height, pixels, gpu, &TextureOptions::default())
    }

    /// 从 RGBA 像素数据创建纹理，并按 `opts.mipmaps` 生成 mip 链。
    ///
    /// - [`MipmapPolicy::None`]（默认）等价于 [`Texture::from_rgba`]：只有基级。
    /// - [`MipmapPolicy::Box`]：链在 CPU 侧算好后逐级 `write_texture`，
    ///   `mip_level_count = 1 + 链长`。
    ///
    /// 生成发生在**解码之后、上传之前**，是纯 CPU 计算：不产生额外 GPU 提交，
    /// 也不影响帧循环（`queue.write_texture` 只是排队拷贝，随下一次 submit 执行）。
    pub fn from_rgba_with_options(
        width: u32,
        height: u32,
        pixels: &[u8],
        gpu: &GpuContext,
        opts: &TextureOptions,
    ) -> Self {
        assert!(
            width > 0 && height > 0,
            "Texture::from_rgba: width/height must be > 0 (got {width}x{height})"
        );
        let needed = (width as usize) * (height as usize) * 4;
        assert!(
            pixels.len() >= needed,
            "Texture::from_rgba: pixel buffer too short (need {needed} bytes for {width}x{height} RGBA, got {})",
            pixels.len()
        );
        let mips = opts.mipmaps.generate(width, height, pixels);
        let chain: Vec<&[u8]> = mips.iter().map(|level| level.as_slice()).collect();
        Self::build_chain(width, height, pixels, &chain, gpu)
    }

    /// 用调用方提供的整条 mip 链创建纹理：引擎**不生成**，只校验 + 逐级上传。
    ///
    /// `levels[0]` 是基级（尺寸 `width × height`），`levels[1]` 起是第 1、2… 级
    /// （尺寸 `max(1, w/2) × max(1, h/2)` 起逐级减半），末级为 1×1；尺寸由宽高按
    /// WebGPU 的 mip 规则推出，不需要另传。
    ///
    /// 校验（panic，都是调用方编程错误）：`levels` 为空、基级字节数不足
    /// `width * height * 4`、级数超过 `floor(log2(max(w, h)))`、某级字节数不足。
    pub fn from_rgba_mips(width: u32, height: u32, levels: &[&[u8]], gpu: &GpuContext) -> Self {
        assert!(
            width > 0 && height > 0,
            "Texture::from_rgba_mips: width/height must be > 0 (got {width}x{height})"
        );
        let Some((base, mips)) = levels.split_first() else {
            panic!("Texture::from_rgba_mips: levels must contain at least the base level");
        };
        let needed = (width as usize) * (height as usize) * 4;
        assert!(
            base.len() >= needed,
            "Texture::from_rgba_mips: base level too short (need {needed} bytes for {width}x{height} RGBA, got {})",
            base.len()
        );
        Self::validate_chain(width, height, mips);
        Self::build_chain(width, height, base, mips, gpu)
    }

    /// 校验调用方提供的 mip 链（级数上限 + 每级尺寸/长度）。
    fn validate_chain(width: u32, height: u32, levels: &[&[u8]]) {
        let max_extra = max_extra_levels(width, height);
        assert!(
            levels.len() as u32 <= max_extra,
            "Texture::from_rgba_mips: {} mip levels given, but {}x{} allows at most {}",
            levels.len(),
            width,
            height,
            max_extra
        );
        for (i, data) in levels.iter().enumerate() {
            let level = i as u32 + 1;
            let (level_w, level_h) = level_size(width, height, level);
            let need = (level_w as usize) * (level_h as usize) * 4;
            assert!(
                data.len() >= need,
                "Texture::from_rgba_mips: level {level} ({level_w}x{level_h}) needs {need} bytes, got {}",
                data.len()
            );
        }
    }

    /// 建纹理并逐级上传（`base` 是基级，`mips` 是基级以外的各级）。
    fn build_chain(width: u32, height: u32, base: &[u8], mips: &[&[u8]], gpu: &GpuContext) -> Self {
        let mip_level_count = 1 + mips.len() as u32;
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("vireo texture"),
            size,
            mip_level_count,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        write_level(gpu, &texture, 0, width, height, base);
        for (i, data) in mips.iter().enumerate() {
            let level = i as u32 + 1;
            let (level_w, level_h) = level_size(width, height, level);
            write_level(gpu, &texture, level, level_w, level_h, data);
        }
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("texture bind group"),
            layout: &gpu.texture_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&gpu.default_sampler),
                },
            ],
        });
        Self {
            texture,
            view,
            bind_group,
            width,
            height,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            placeholder: false,
            mip_levels: mip_level_count,
        }
    }

    /// 换本纹理的采样器（原地）：按新 `SamplerOptions` 重建 bind group。
    ///
    /// 只影响之后 `set_texture` 录的段（已录段拿的是旧 bind group 快照，不变）。
    /// 非法的参数组合（`anisotropy < 1`、`anisotropy > 1` 配 Nearest、lod 区间非法）
    /// 属调用方编程错误，直接 `assert!`。
    pub fn set_sampler(&mut self, gpu: &GpuContext, opts: &SamplerOptions) {
        self.bind_group = self.sampler_bind_group(gpu, opts);
    }

    /// 同一张 image、另一套采样：共享 texture/view（句柄 clone，零重传），
    /// 只按 `opts` 建新 bind group。同一帧内同图多套采样混用走这个；
    /// 只要单套走 `set_sampler`（不产生多余对象）。
    pub fn with_sampler(&self, gpu: &GpuContext, opts: &SamplerOptions) -> Texture {
        Texture {
            texture: self.texture.clone(),
            view: self.view.clone(),
            bind_group: self.sampler_bind_group(gpu, opts),
            width: self.width,
            height: self.height,
            format: self.format,
            placeholder: self.placeholder,
            mip_levels: self.mip_levels,
        }
    }

    /// 按采样器选项建 bind group（`set_sampler` / `with_sampler` 共用）。
    fn sampler_bind_group(&self, gpu: &GpuContext, opts: &SamplerOptions) -> wgpu::BindGroup {
        opts.validate();
        make_bind_group(
            &gpu.device,
            &gpu.texture_bind_group_layout,
            &self.view,
            &gpu.sampler_for(opts),
        )
    }

    /// 切换本纹理的 address mode（[`SamplerOptions::address`] 的单项糖）。
    ///
    /// 警告：Repeat/MirrorRepeat ＋ 拼 atlas＝wrap 渗色（采到邻区域甚至对边，
    /// 半 texel 内收救不了），要 gutter 或独占整图。单图平铺（tiling 背景）随便用。
    pub fn set_address_mode(&mut self, gpu: &GpuContext, mode: wgpu::AddressMode) {
        self.set_sampler(
            gpu,
            &SamplerOptions {
                address: mode,
                ..SamplerOptions::DEFAULT
            },
        );
    }

    /// 同一张 image、另一种 address mode（[`SamplerOptions::address`] 的单项糖）。
    pub fn with_address_mode(&self, gpu: &GpuContext, mode: wgpu::AddressMode) -> Texture {
        self.with_sampler(
            gpu,
            &SamplerOptions {
                address: mode,
                ..SamplerOptions::DEFAULT
            },
        )
    }

    /// 像素区域转换为归一化 UV 坐标 (u0, v0, u1, v1)。
    pub fn uv(&self, px: u32, py: u32, pw: u32, ph: u32) -> (f32, f32, f32, f32) {
        let w = self.width as f32;
        let h = self.height as f32;
        (
            px as f32 / w,
            py as f32 / h,
            (px + pw) as f32 / w,
            (py + ph) as f32 / h,
        )
    }
}

// ---- 解码结果 ---------------------------------------------------------------

/// 解码后的贴图像素：RGBA8、sRGB 编码、straight alpha（非预乘）。
///
/// 由 [`Texture::decode_file`] / [`Texture::decode_bytes`] 产出，给自定义 mip 算法
/// 用：自己算好各级后连同基级一起交给 [`Texture::from_rgba_mips`]。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedImage {
    /// 宽（像素）。
    pub width: u32,
    /// 高（像素）。
    pub height: u32,
    /// 基级像素，长度 = `width * height * 4`。
    pub rgba: Vec<u8>,
}

// ---- 采样 / mip 选项 ---------------------------------------------------------

/// 纹理采样选项（[`Texture::set_sampler`] / [`Texture::with_sampler`]）。
///
/// 每个 [`Texture`] 自带 bind group（binding 1 是采样器），所以采样策略是**逐纹理**
/// 的粒度；同一张贴图要两套采样时用 [`Texture::with_sampler`]（共享 texture/view，
/// 只重建 bind group）。
///
/// 默认值 [`SamplerOptions::DEFAULT`] 与引入本结构之前的内部采样器逐位等价。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SamplerOptions {
    /// 放大/缩小过滤（`mag = min`）。默认 Linear。
    pub filter: wgpu::FilterMode,
    /// mip 级之间的过滤。默认 Nearest（无三线性）；配合 mip 链时通常想要 Linear。
    pub mipmap_filter: wgpu::MipmapFilterMode,
    /// 三轴同一个 address mode。默认 ClampToEdge。
    pub address: wgpu::AddressMode,
    /// 各向异性倍数，`1` = 关闭。**`> 1` 要求 `filter == Linear`**（wgpu 规范限制）。
    pub anisotropy: u16,
    /// LOD 下限（钳制采样级）。默认 0。
    pub lod_min_clamp: f32,
    /// LOD 上限。默认 32（= 不受限）；超过纹理自身 mip 级数没有副作用
    /// （采样本来就取不到不存在的级）。wgpu 的采样器**没有** LOD bias 字段。
    pub lod_max_clamp: f32,
}

impl Default for SamplerOptions {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl SamplerOptions {
    /// 与内部默认采样器一致：Linear / mipmap Nearest / ClampToEdge / aniso 1 / 0..=32。
    pub const DEFAULT: Self = Self {
        filter: wgpu::FilterMode::Linear,
        mipmap_filter: wgpu::MipmapFilterMode::Nearest,
        address: wgpu::AddressMode::ClampToEdge,
        anisotropy: 1,
        lod_min_clamp: 0.0,
        lod_max_clamp: 32.0,
    };

    /// 三线性：Linear + mipmap Linear（配合 mip 链消除缩小闪烁）。
    pub const TRILINEAR: Self = Self {
        filter: wgpu::FilterMode::Linear,
        mipmap_filter: wgpu::MipmapFilterMode::Linear,
        address: wgpu::AddressMode::ClampToEdge,
        anisotropy: 1,
        lod_min_clamp: 0.0,
        lod_max_clamp: 32.0,
    };

    /// 像素风：Nearest 放大/缩小（像素级 UI、小图标保持硬边）。
    pub const PIXEL_ART: Self = Self {
        filter: wgpu::FilterMode::Nearest,
        mipmap_filter: wgpu::MipmapFilterMode::Nearest,
        address: wgpu::AddressMode::ClampToEdge,
        anisotropy: 1,
        lod_min_clamp: 0.0,
        lod_max_clamp: 32.0,
    };

    /// 校验参数组合；非法组合属**调用方编程错误**，直接 `assert!`。
    pub(crate) fn validate(&self) {
        assert!(
            self.anisotropy >= 1,
            "SamplerOptions: anisotropy must be >= 1 (got {})",
            self.anisotropy
        );
        assert!(
            self.anisotropy == 1 || self.filter == wgpu::FilterMode::Linear,
            "SamplerOptions: anisotropy > 1 requires filter == Linear (wgpu spec), got filter {:?}",
            self.filter
        );
        assert!(
            self.lod_min_clamp.is_finite() && self.lod_min_clamp >= 0.0,
            "SamplerOptions: lod_min_clamp must be finite and >= 0 (got {})",
            self.lod_min_clamp
        );
        assert!(
            self.lod_max_clamp.is_finite() && self.lod_max_clamp >= self.lod_min_clamp,
            "SamplerOptions: lod_max_clamp must be finite and >= lod_min_clamp ({}) (got {})",
            self.lod_min_clamp,
            self.lod_max_clamp
        );
    }
}

/// 纹理创建期选项。
///
/// 形态是「公开字段 + [`Default`] + struct update」，不引入 builder 终止符：
///
/// ```
/// # use vireo::texture::{MipmapPolicy, TextureOptions};
/// let opts = TextureOptions {
///     mipmaps: MipmapPolicy::Box,
///     ..Default::default()
/// };
/// ```
///
/// [`TextureOptions::default()`] 与引入 mip 之前的 `Texture::from_rgba` 逐位一致
/// （不生成 mip、只有基级）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextureOptions {
    /// mip 链生成策略。默认 [`MipmapPolicy::None`]。
    ///
    /// 生成发生在创建时（CPU 侧、上传前），创建后级数不可变。
    pub mipmaps: MipmapPolicy,
}

/// mip 链生成策略。默认 [`MipmapPolicy::None`]。
///
/// # 为什么是"策略"而不是"引擎自动生成"
///
/// mip 链属于**纹理资源本身**（与格式、尺寸同级）：要不要生成、用什么滤波、
/// 透明区域怎么加权，都是调用方的资源决策。引擎只提供按**显式策略**实现的纯函数
/// 生成器（[`MipmapPolicy::generate`]）与逐级上传入口，不在 `Texture::from_*` 里
/// 自行决定，也不会产生隐式 GPU 提交。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MipmapPolicy {
    /// 不生成 mip（默认）：纹理只有基级，与引入 mip 之前逐位一致。
    #[default]
    None,
    /// 盒式滤波，在**线性光强空间 + alpha 预乘**下做块平均。
    ///
    /// 流水线：sRGB 解码 → `rgb *= a`（预乘）→ 块平均 → `rgb /= a`（反预乘）
    /// → sRGB 编码。
    ///
    /// - 直接在 sRGB 字节上平均会让缩小结果整体偏暗（0/255 两色平均得 128，
    ///   而线性光强的一半对应 sRGB 188）；
    /// - 不做预乘会让透明像素的黑色 rgb 把边缘拉灰/拉黑。
    ///
    /// 尺寸按 `max(1, floor(prev / 2))` 递减（WebGPU 的 mip 尺寸规则）；非 2 的幂
    /// 的奇数行/列按实际覆盖到的源像素个数平均（例如 3 → 1 会平均 3 个）。
    Box,
}

impl MipmapPolicy {
    /// 本策略对 `width × height` 纹理会产生多少级 mip（**含**基级）。
    ///
    /// [`MipmapPolicy::None`] 恒为 1；[`MipmapPolicy::Box`] 为
    /// `floor(log2(max(width, height))) + 1`。
    pub fn chain_len(self, width: u32, height: u32) -> u32 {
        assert!(
            width > 0 && height > 0,
            "MipmapPolicy::chain_len: width/height must be > 0 (got {width}x{height})"
        );
        match self {
            Self::None => 1,
            Self::Box => u32::BITS - width.max(height).leading_zeros(),
        }
    }

    /// 生成本策略下**除基级以外**的所有 mip 级，按级序返回：`v[0]` 是第 1 级
    /// （尺寸 `max(1, w/2) × max(1, h/2)`），最后一级为 1×1。
    ///
    /// `rgba` 是基级像素，语义与 `Rgba8UnormSrgb` 一致：RGB 为 sRGB 编码、
    /// alpha 线性、straight（非预乘）。像素不足 `w * h * 4` 字节属于调用方
    /// 编程错误，直接 `assert!`。
    ///
    /// [`MipmapPolicy::None`] 返回空 `Vec`（不产生任何级）。
    pub fn generate(self, width: u32, height: u32, rgba: &[u8]) -> Vec<Vec<u8>> {
        assert!(
            width > 0 && height > 0,
            "MipmapPolicy::generate: width/height must be > 0 (got {width}x{height})"
        );
        let needed = (width as usize) * (height as usize) * 4;
        assert!(
            rgba.len() >= needed,
            "MipmapPolicy::generate: pixel buffer too short (need {needed} bytes for {width}x{height} RGBA, got {})",
            rgba.len()
        );
        match self {
            Self::None => Vec::new(),
            Self::Box => box_chain(width, height, rgba),
        }
    }
}

/// 第 `level` 级 mip 的尺寸：`max(1, base >> level)`（WebGPU 的 mip 尺寸规则）。
fn level_size(width: u32, height: u32, level: u32) -> (u32, u32) {
    let shift = level.min(31);
    ((width >> shift).max(1), (height >> shift).max(1))
}

/// 基级之外**最多**允许的 mip 级数：`floor(log2(max(width, height)))`。
fn max_extra_levels(width: u32, height: u32) -> u32 {
    u32::BITS - width.max(height).leading_zeros() - 1
}

/// 上传一级 mip（RGBA8：`bytes_per_row = 4 * 宽`）。
fn write_level(
    gpu: &GpuContext,
    texture: &wgpu::Texture,
    level: u32,
    width: u32,
    height: u32,
    data: &[u8],
) {
    gpu.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: level,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4 * width),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

/// 盒式 mip 链：基级 → 预乘线性的 f32 缓冲，逐级块平均，每级输出 straight sRGB 字节。
fn box_chain(width: u32, height: u32, rgba: &[u8]) -> Vec<Vec<u8>> {
    let mut cur_w = width;
    let mut cur_h = height;
    let mut cur: Vec<[f32; 4]> = Vec::with_capacity((width as usize) * (height as usize));
    for px in rgba
        .chunks_exact(4)
        .take((width as usize) * (height as usize))
    {
        let a = px[3] as f32 / 255.0;
        cur.push([
            srgb_to_linear(px[0] as f32 / 255.0) * a,
            srgb_to_linear(px[1] as f32 / 255.0) * a,
            srgb_to_linear(px[2] as f32 / 255.0) * a,
            a,
        ]);
    }
    let mut levels = Vec::with_capacity((MipmapPolicy::Box.chain_len(width, height) - 1) as usize);
    while cur_w > 1 || cur_h > 1 {
        let next_w = (cur_w / 2).max(1);
        let next_h = (cur_h / 2).max(1);
        let next = box_downsample(&cur, cur_w, cur_h, next_w, next_h);
        levels.push(unpremultiplied_srgb(&next));
        cur = next;
        cur_w = next_w;
        cur_h = next_h;
    }
    levels
}

/// 预乘线性缓冲的块平均：每个目标像素平均它覆盖到的源像素（整数区间，无需插值）。
fn box_downsample(src: &[[f32; 4]], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<[f32; 4]> {
    let mut out = Vec::with_capacity((dw as usize) * (dh as usize));
    for y in 0..dh {
        let sy0 = (y * sh) / dh;
        let sy1 = (((y + 1) * sh) / dh).max(sy0 + 1).min(sh);
        for x in 0..dw {
            let sx0 = (x * sw) / dw;
            let sx1 = (((x + 1) * sw) / dw).max(sx0 + 1).min(sw);
            let mut acc = [0.0f32; 4];
            let mut n = 0.0f32;
            for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let p = src[(sy * sw + sx) as usize];
                    acc[0] += p[0];
                    acc[1] += p[1];
                    acc[2] += p[2];
                    acc[3] += p[3];
                    n += 1.0;
                }
            }
            out.push([acc[0] / n, acc[1] / n, acc[2] / n, acc[3] / n]);
        }
    }
    out
}

/// 预乘线性 → straight sRGB 字节（alpha 保持线性）。
fn unpremultiplied_srgb(pixels: &[[f32; 4]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pixels.len() * 4);
    for p in pixels {
        let a = p[3].clamp(0.0, 1.0);
        let (r, g, b) = if a > 1e-6 {
            (p[0] / a, p[1] / a, p[2] / a)
        } else {
            (0.0, 0.0, 0.0)
        };
        out.push(linear_to_srgb_u8(r));
        out.push(linear_to_srgb_u8(g));
        out.push(linear_to_srgb_u8(b));
        out.push((a * 255.0 + 0.5) as u8);
    }
    out
}

/// sRGB 编码值 → 线性光强（0..1）。
fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// 线性光强 → sRGB 编码值（0..1），先钳到合法区间。
fn linear_to_srgb(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

/// 线性光强 → sRGB 字节（四舍五入）。
fn linear_to_srgb_u8(c: f32) -> u8 {
    (linear_to_srgb(c) * 255.0 + 0.5) as u8
}

/// 以指定 view＋sampler 建纹理 bind group（from_*/set/with 共用形状）。
fn make_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("texture bind group"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

/// 生成 ffcc00 / 6699ff 棋盘 missing 纹理（8x8），并标记为占位图。
///
/// 只由 [`Texture::placeholder`] 调用；`from_*` 不会再静默产出它。
fn create_missing_checker(gpu: &GpuContext) -> Texture {
    const W: u32 = 8;
    const H: u32 = 8;
    let mut data = Vec::with_capacity((W * H * 4) as usize);
    let c0 = [0xffu8, 0xcc, 0x00, 0xff]; // #ffcc00
    let c1 = [0x66u8, 0x99, 0xff, 0xff]; // #6699ff
    for y in 0..H {
        for x in 0..W {
            let c = if ((x ^ y) & 1) == 0 { c0 } else { c1 };
            data.extend_from_slice(&c);
        }
    }
    let mut tex = Texture::from_rgba(W, H, &data, gpu);
    tex.placeholder = true;
    tex
}

#[cfg(test)]
mod sampler_option_tests {
    use super::SamplerOptions;

    /// 三个预设都必须自身合法，且默认值就是 `DEFAULT`。
    #[test]
    fn presets_are_valid_and_distinct() {
        assert_eq!(SamplerOptions::default(), SamplerOptions::DEFAULT);
        SamplerOptions::DEFAULT.validate();
        SamplerOptions::TRILINEAR.validate();
        SamplerOptions::PIXEL_ART.validate();
        assert_eq!(
            SamplerOptions::TRILINEAR.mipmap_filter,
            wgpu::MipmapFilterMode::Linear
        );
        assert_eq!(SamplerOptions::PIXEL_ART.filter, wgpu::FilterMode::Nearest);
        assert_ne!(SamplerOptions::TRILINEAR, SamplerOptions::DEFAULT);
    }

    /// `anisotropy > 1` 必须配 Linear（wgpu 规范限制）。
    #[test]
    #[should_panic(expected = "anisotropy > 1 requires filter == Linear")]
    fn anisotropy_with_nearest_panics() {
        SamplerOptions {
            filter: wgpu::FilterMode::Nearest,
            anisotropy: 4,
            ..SamplerOptions::DEFAULT
        }
        .validate();
    }

    #[test]
    #[should_panic(expected = "anisotropy must be >= 1")]
    fn zero_anisotropy_panics() {
        SamplerOptions {
            anisotropy: 0,
            ..SamplerOptions::DEFAULT
        }
        .validate();
    }

    /// lod 区间必须有序且有限。
    #[test]
    #[should_panic(expected = "lod_max_clamp must be finite and >= lod_min_clamp")]
    fn inverted_lod_range_panics() {
        SamplerOptions {
            lod_min_clamp: 4.0,
            lod_max_clamp: 1.0,
            ..SamplerOptions::DEFAULT
        }
        .validate();
    }

    #[test]
    #[should_panic(expected = "lod_min_clamp must be finite and >= 0")]
    fn negative_lod_min_panics() {
        SamplerOptions {
            lod_min_clamp: -1.0,
            ..SamplerOptions::DEFAULT
        }
        .validate();
    }

    /// 采样器缓存键按位区分 f32：lod 上限不同就是不同采样器，相同选项必须命中同一键。
    #[test]
    fn sampler_key_distinguishes_options() {
        use crate::gpu::SamplerKey;
        let default_key = SamplerKey::of(&SamplerOptions::DEFAULT);
        assert_eq!(default_key, SamplerKey::of(&SamplerOptions::default()));
        assert_ne!(default_key, SamplerKey::of(&SamplerOptions::TRILINEAR));
        assert_ne!(default_key, SamplerKey::of(&SamplerOptions::PIXEL_ART));
        assert_ne!(
            default_key,
            SamplerKey::of(&SamplerOptions {
                lod_max_clamp: 8.0,
                ..SamplerOptions::DEFAULT
            })
        );
    }
}

#[cfg(test)]
mod mip_tests {
    use super::{MipmapPolicy, TextureOptions};

    fn first_level(w: u32, h: u32, px: &[u8]) -> Vec<u8> {
        MipmapPolicy::Box
            .generate(w, h, px)
            .into_iter()
            .next()
            .expect("Box 策略至少要生成 1 级")
    }

    /// `None` 不产生任何级，级数恒为 1。
    #[test]
    fn none_generates_nothing() {
        assert_eq!(MipmapPolicy::None.chain_len(64, 32), 1);
        assert!(MipmapPolicy::None.generate(2, 2, &[255u8; 16]).is_empty());
    }

    /// 级数 = floor(log2(max(w, h))) + 1（WebGPU 的 mip 尺寸规则）。
    #[test]
    fn chain_len_follows_webgpu_rule() {
        assert_eq!(MipmapPolicy::Box.chain_len(1, 1), 1);
        assert_eq!(MipmapPolicy::Box.chain_len(2, 2), 2);
        assert_eq!(MipmapPolicy::Box.chain_len(3, 3), 2);
        assert_eq!(MipmapPolicy::Box.chain_len(256, 256), 9);
        assert_eq!(MipmapPolicy::Box.chain_len(1, 256), 9);
        assert_eq!(MipmapPolicy::Box.chain_len(5, 7), 3);
    }

    /// 级尺寸辅助函数与 WebGPU 规则一致（含 1 的下限，逐级上传靠它定 Extent3d）。
    #[test]
    fn level_size_matches_halving_rule() {
        assert_eq!(super::level_size(256, 256, 0), (256, 256));
        assert_eq!(super::level_size(5, 7, 1), (2, 3));
        assert_eq!(super::level_size(5, 7, 2), (1, 1));
        assert_eq!(super::level_size(1, 9, 3), (1, 1));
        assert_eq!(super::level_size(1, 1, 8), (1, 1));
    }

    /// 默认选项不产生 mip：级数 1，与引入 mip 之前的 `from_rgba` 一致。
    #[test]
    fn default_options_request_no_mips() {
        let opts = TextureOptions::default();
        assert_eq!(opts.mipmaps, MipmapPolicy::None);
        assert_eq!(opts.mipmaps.chain_len(64, 64), 1);
        assert!(
            opts.mipmaps
                .generate(64, 64, &vec![0u8; 64 * 64 * 4])
                .is_empty()
        );
    }

    /// 基级之外的上限 = floor(log2(max(w, h)))，与 `Box` 的链长自洽。
    #[test]
    fn max_extra_levels_matches_chain_len() {
        assert_eq!(super::max_extra_levels(1, 1), 0);
        assert_eq!(super::max_extra_levels(5, 7), 2);
        assert_eq!(super::max_extra_levels(1, 9), 3);
        assert_eq!(super::max_extra_levels(256, 256), 8);
        for (w, h) in [(1, 1), (5, 7), (1, 9), (256, 256), (3, 2)] {
            assert_eq!(
                1 + super::max_extra_levels(w, h),
                MipmapPolicy::Box.chain_len(w, h),
                "{w}x{h} 的 extra 级数应与 Box 链长一致"
            );
        }
    }

    /// `Box` 自己生成的链恰好满足 `from_rgba_mips` 的校验（不多不少）。
    #[test]
    fn generated_chain_passes_validation() {
        let px = vec![255u8; 5 * 7 * 4];
        let levels = MipmapPolicy::Box.generate(5, 7, &px);
        let refs: Vec<&[u8]> = levels.iter().map(|level| level.as_slice()).collect();
        super::Texture::validate_chain(5, 7, &refs);
    }

    /// 调用方给的链超过上限 → panic。
    #[test]
    #[should_panic(expected = "allows at most")]
    fn too_many_levels_panic() {
        // 2x2 只允许 1 级（1x1）；给 2 级就越界。
        let level = vec![0u8; 4];
        super::Texture::validate_chain(2, 2, &[&level, &level]);
    }

    /// 某级数据不足该级尺寸 → panic。
    #[test]
    #[should_panic(expected = "needs 16 bytes")]
    fn short_level_panics() {
        // 4x4 的第 1 级是 2x2 = 16 字节。
        let level = vec![0u8; 4];
        super::Texture::validate_chain(4, 4, &[&level]);
    }

    /// 每级尺寸按 max(1, prev/2) 递减；非 2 的幂也会收敛到 1×1。
    #[test]
    fn levels_halve_and_cover_odd_sizes() {
        let px = vec![128u8; 5 * 7 * 4];
        let levels = MipmapPolicy::Box.generate(5, 7, &px);
        assert_eq!(levels.len(), 2, "5x7 应为 2x3 + 1x1");
        assert_eq!(levels[0].len(), 2 * 3 * 4);
        assert_eq!(levels[1].len(), 1 * 1 * 4);

        let px = vec![200u8; 1 * 9 * 4];
        let levels = MipmapPolicy::Box.generate(1, 9, &px);
        assert_eq!(levels.len(), 3, "1x9 → 1x4 → 1x2 → 1x1");
        assert_eq!(levels[0].len(), 1 * 4 * 4);
        assert_eq!(levels.last().unwrap().len(), 4);
    }

    /// 块平均必须发生在线性光强空间：0 与 255 各半 ≠ 128，而是 ≈188。
    #[test]
    fn box_averages_in_linear_space() {
        let mut px = Vec::new();
        for c in [0u8, 0, 255, 255] {
            px.extend_from_slice(&[c, c, c, 255]);
        }
        let lvl = first_level(2, 2, &px);
        let v = lvl[0];
        assert!(
            (185..=191).contains(&v),
            "线性空间平均应得到 ≈188（sRGB 直方平均会得到 128），实际 {v}"
        );
        assert_eq!(lvl[3], 255, "不透明像素的 alpha 平均后仍应不透明");
    }

    /// 透明像素不能把边缘拉灰/拉黑：预乘后平均，颜色与 alpha 分离。
    #[test]
    fn transparent_pixels_do_not_gray_edges() {
        let px = [
            255, 0, 0, 255, // 不透明红
            255, 0, 0, 255, // 不透明红
            0, 0, 0, 0, // 全透明
            0, 0, 0, 0, // 全透明
        ];
        let lvl = first_level(2, 2, &px);
        assert!(
            lvl[0] >= 250,
            "预乘平均后红色应保持 ≈255（不预乘会掉到 ≈128），实际 {}",
            lvl[0]
        );
        assert_eq!(lvl[1], 0);
        assert_eq!(lvl[2], 0);
        assert_eq!(lvl[3], 128, "alpha 应为 50%");
    }

    /// 纯色纹理在 sRGB ↔ 线性往返后应逐级稳定（允许 ±1 的量化误差）。
    #[test]
    fn uniform_color_survives_roundtrip() {
        let base = [100u8, 150, 200, 77];
        let px: Vec<u8> = base.iter().copied().cycle().take(4 * 4 * 4).collect();
        let levels = MipmapPolicy::Box.generate(4, 4, &px);
        assert_eq!(levels.len(), 2);
        for lvl in &levels {
            for chunk in lvl.chunks_exact(4) {
                for i in 0..4 {
                    assert!(
                        chunk[i].abs_diff(base[i]) <= 1,
                        "级内像素 {chunk:?} 偏离基级 {base:?} 超过 1"
                    );
                }
            }
        }
    }

    #[test]
    #[should_panic(expected = "width/height must be > 0")]
    fn zero_size_panics() {
        let _ = MipmapPolicy::Box.chain_len(0, 4);
    }

    #[test]
    #[should_panic(expected = "pixel buffer too short")]
    fn short_buffer_panics() {
        let _ = MipmapPolicy::Box.generate(4, 4, &[0u8; 12]);
    }
}
