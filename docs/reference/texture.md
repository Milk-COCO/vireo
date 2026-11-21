# 纹理与采样

vireo 的贴图 API 分三件事：**从哪来**（解码 / 像素 / 外部纹理）、**要不要 mip 链**
（创建时决定）、**怎么采样**（`SamplerOptions`，可随时换）。本文按这三层说明默认行为、
可调项与成本。

## 1. 数据从哪来

| 入口 | 说明 |
|---|---|
| [`Texture::from_file`] / `from_bytes` | 引擎解码 png/jpg/bmp，失败返回 `VireoError` |
| `Texture::from_rgba` | 调用方给 RGBA8 像素 |
| `Texture::placeholder` | 显式要棋盘占位图（`from_*` 不会再静默变成占位图） |
| `App::load_texture` / `load_texture_or_placeholder` | 走 `Source`（安卓 APK / 桌面 asset root / 文件系统），后者失败也继续画 |
| `Texture::new` | 离屏渲染目标（`target()` 拿来画） |
| `Texture::wrap` | 用现成 `wgpu::Texture` + bind group 包装（compute / 自建 pass 产出） |

像素语义固定为 `Rgba8UnormSrgb`：**RGB 是 sRGB 编码、alpha 线性、straight（非预乘）**。

## 2. 默认采样策略

新建纹理绑定内部默认采样器，等价于 `SamplerOptions::DEFAULT`：

| 项 | 默认值 |
|---|---|
| 放大 / 缩小过滤 | `Linear` / `Linear` |
| mip 级之间 | `Nearest`（即没有三线性） |
| address mode（三轴） | `ClampToEdge` |
| 各向异性 | `1`（关闭） |
| LOD 钳制 | `0 ..= 32` |
| mip 链 | **不生成**（`MipmapPolicy::None`，只有基级） |

也就是说：不主动配置时，**缩小只有基级双线性**，没有 mipmap、没有 nearest 选项。

## 3. mip 链是资源的一部分

mip 级数在**创建时**决定，之后不可变（wgpu 不支持给已有纹理追加级数）。
没有隐式 mip：引擎不会"顺手"替你生成，也不会为它插入任何 GPU 提交。

### 3.1 引擎按显式策略生成

```rust
let tex = app.load_texture_with_options(
    Source::asset("note.png"),
    &TextureOptions { mipmaps: MipmapPolicy::Box },
)?;
```

`MipmapPolicy::Box` 的算法：sRGB 解码 → `rgb *= a`（预乘）→ 块平均 → `rgb /= a`
（反预乘）→ sRGB 编码。两个细节决定观感：

- **必须在线性光强空间平均**：sRGB 字节直方平均会让缩小结果整体偏暗（0 与 255 各半
  应得 ≈188，直方平均只有 128）。
- **必须按预乘平均**：否则透明像素的黑色 rgb 会把边缘拉灰/拉黑。

级尺寸按 `max(1, prev/2)` 递减，非 2 的幂按实际覆盖到的源像素个数平均（3→1 平均 3 个）。

也可以用纯函数自己算：`MipmapPolicy::Box.chain_len(w, h)` / `.generate(w, h, rgba)`
返回基级以外的各级字节。

### 3.2 调用方给整链

```rust
// levels[0] = 基级，levels[1..] 逐级减半，末级 1×1
let tex = Texture::from_rgba_mips(w, h, &levels, &gpu);
```

引擎只校验（级数上限、每级尺寸与字节数）并逐级上传，**不算任何东西**。

### 3.3 自定义算法

`MipmapPolicy` 覆盖不了的需求（Kaiser 滤波、atlas 专用处理、自己的 alpha 策略）：

```rust
let img = Texture::decode_file("assets/atlas.png")?;   // { width, height, rgba }
let levels = my_mip_algorithm(&img);                    // 自己算
let tex = Texture::from_rgba_mips(img.width, img.height, &levels, &gpu);
```

**不能 retrofit**：已有纹理无法变成带 mip 的。免重解码的升级路径只有
`copy_texture_to_texture` 把基级搬进新纹理的 mip0，再自己生成其余级。

## 4. 采样选项

```rust
tex.set_sampler(&gpu, &SamplerOptions::TRILINEAR);   // 原地换（重建 bind group）
let pixel = tex.with_sampler(&gpu, &SamplerOptions::PIXEL_ART); // 共享 texture/view
```

| 字段 | 说明 |
|---|---|
| `filter` | 放大+缩小过滤，`Linear` / `Nearest` |
| `mipmap_filter` | mip 级间过滤，`Linear` = 三线性 |
| `address` | 三轴同一个 address mode |
| `anisotropy` | `1` = 关闭；**`> 1` 要求 `filter == Linear`**（wgpu 规范） |
| `lod_min_clamp` / `lod_max_clamp` | LOD 钳制；上限超过实际级数没有副作用 |

预设：`SamplerOptions::DEFAULT`（= 默认采样器）/ `TRILINEAR` / `PIXEL_ART`。
非法组合（`anisotropy < 1`、`anisotropy > 1` 配 Nearest、lod 区间倒置或 NaN）直接 panic。

采样策略是**逐纹理**粒度：每张纹理自带 bind group。同一张贴图要两套采样时用
`with_sampler`（共享 texture/view，只多一个 bind group）。

## 5. 常见配方

| 需求 | 配方 |
|---|---|
| 像素风 / 像素级 UI / 小图标保持硬边 | `SamplerOptions::PIXEL_ART`，不要 mip |
| 普通贴图缩小到很小、移动时闪烁 | `MipmapPolicy::Box` + `SamplerOptions::TRILINEAR` |
| 长条 / 斜向压缩（hold body 等） | 同上 + `anisotropy: 4..16`（保持 `filter: Linear`） |
| 平铺背景 | `address: Repeat` |
| atlas（拼图集） | **不要开 mip**（相邻子图会互相渗色）；必要时每个子图留 gutter 并单独成图 |

## 6. 成本

- **显存**：mip 链让纹理多占约 33%（`1 + 1/4 + 1/16 + … = 4/3`）。
- **上传**：整链拷贝量也是基级的 4/3；`queue.write_texture` 只是排队拷贝，随下一次
  `submit` 执行，**不产生额外提交**，也不改变帧循环结构。
- **生成**：`MipmapPolicy::Box` 是纯 CPU 计算，发生在解码之后、上传之前；一张 256×256
  贴图的整链生成是微秒级，与帧无关。
- **采样**：有 mip 时片元着色器按屏幕导数选级，无额外 draw call。

## 7. 已知限制与逃生口

- **没有 LOD bias**：wgpu 的 `SamplerDescriptor` 没有该字段，只能靠
  `textureSampleBias`（要给所有 shape shader 加参数）。可用的替代是
  `lod_min_clamp` / `lod_max_clamp`。
- **离屏目标没有 mip**：`Texture::new` 仍是单级。要在显存内容上生成 mip，需要自己的
  encoder + 提交时机，属调用方决定。
- **文字图集不走 mip**：字形图集用 `textureSampleLevel(.., 0.0)` 采样，不受采样选项影响。
- **外部纹理的 mip 归调用方**：`Texture::wrap` 只读取实际级数，不生成。
- **逃生口**：`GpuContext` 的 `device` / `queue` / `texture_bind_group_layout` 都是公开的，
  可以完全绕开本模块自带纹理/sampler，自行建 `wgpu::Texture` + bind group 再 `wrap`。
