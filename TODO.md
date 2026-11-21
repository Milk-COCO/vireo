# TODO

按「阻塞程度」排。每条都写了**为什么还没做**和**做之前需要什么**，避免变成
无信息量的愿望清单。

**已完成 / 已否决**的条目已归档到内部文档（不随仓库发布）
（WSA、16 KB page size 的三轮返工记录、`onStop`/`onDestroy`、`onTrimMemory`、emoji COLRv1、
Android 字体白名单、触摸轮询、`on_*` 提前注册、随包资源、SAF、resume 后 surface 重建、
剩余 Android 缺口、弧线描边、`instance_*` 栈溢出、`## 已完成 / 已否决` 结论表等）。
本文件只留**未完成**项。

---

## 环境

### 多 ABI：模板已支持，但仍建议带 x86_64

`examples/android/build.gradle` 现在是 ABI→triple 映射（`arm64-v8a` + `x86_64`）。
加 ABI 只要加一行。虽然本机 WSA 用不上，但**换一台有 GPU 的机器就能立刻测**，
不必重新改构建配置。

---

## Android

### 16 KB page size：静态已合规，仍欠两项实测

静态判据两条都已修好（`examples/android/.cargo/config.toml` 显式传 `max-page-size` +
`common-page-size`；`examples/android/check-16kb.ps1` 同时校验两条判据）。原理、
三轮返工与实测表见归档的「16 KB page size」节。

仍欠：

1. **16 KB 环境实测** —— 静态全绿 ≠ 真机不炸。需要 Android 15 的
   "Google APIs Experimental 16 KB Page Size ARM64 v8a" 镜像或 16K 真机：
   ```bash
   adb shell getconf PAGE_SIZE     # 期望 16384
   ```
2. **AAB 验证** —— 模板只出 APK。改发 `.aab` 时 bundletool **不会**自动 zipalign：
   ```bash
   bundletool dump config --bundle=app-release.aab | Select-String alignment
   #   须 PAGE_ALIGNMENT_16K
   ```

**Play 截止日期是 2027-02-01**（不是之前写的 2025-11，那是旧表述）。

**相关**：`examples/android/README.md` §5（含完整原理与验证清单）

---

### 待验证清单（只剩未验项）

| # | 项 | 现状 | 怎么验 |
|---|---|---|---|
| 4 | API 31/32 分档（返回键 legacy、disable 向后兼容分支） | 搁置（2026-10-16）：有真机但它是 API 37，31/32 验不了；且 5559 实测发现 legacy `onBackPressed` 会被 GameTextInput 连接吃掉（31/32 返回键可能全死），修要改 Java 拦截，用户决定先不管 MuMu 系问题 | — |
| 6 | 16K 页设备运行 | 静态检查双 ABI 全绿（NDK 28.2），两台模拟器都是 4K 页 | 需 16K 物理设备 |
| 9 | 5559 实例 EGL 窗口 surface `BAD_ALLOC` 根因（待定排查） | 已知：GPU 栈全通（离屏像素精确），只有窗口 surface 建不出；同产品 API35 实例 GLES 60fps 正常，故非系统性不兼容。排查步骤：① 切 MuMu12 设置里的渲染后端（DirectX/OpenGL 互换）重验；② 删掉重建该 MuMu12 实例；③ 若仍复现→写原生 EGL 多配置探针（wgpu 式最小配置 vs 手游式 RGB888+DEPTH16，看哪种成功），verdict 是「wgpu 配置挑剔」还是「实例全坏」 | 用户侧操作 + 按需写探针 |

已 ✅ 验证过的行（SAF 单文件流程 / SAF 持久化 / RTL / 振动物理震感 / `on_memory_warning` /
弱 GPU 驱动 `NOPERSPECTIVE_QUALIFIER`）与「不可验证 / 否决」的行（`keyboard` configChange、
重入 guard 观测、`singleTask`）见归档里的完整原表。

---

## 非 Android

### 纹理缩小采样：无过滤选择 / 无 mipmap（2026-11-21）

vault 的 Note Lane 把 skin note 贴图缩到约 20–30px 时明显糊/闪。排查确认不是调用方
单方面画太小：vireo 纹理 API 没有任何缩小采样手段 —— `mip_level_count` 写死 1、
`from_*` 固定绑定 `Linear/Linear`、`sampler_for` 只切 address mode、
`non_filtering_sampler` 是 `pub(crate)`、没有 `mipmap_filter` / `anisotropy` / lod clamp。

- 完整缺陷清单（D1–D8）、复现与实机证据：内部 issue 记录（2026-11-21，纹理缩小采样）
- 实现计划（已定形态）：内部计划文档（纹理 mip 实现计划）

**形状已定（2026-11-21）**：`MipmapPolicy::{None, Box}`（默认 `None`，与今天逐位相同；
CPU 侧 sRGB 线性化 → 预乘平均 → 反预乘）+ `TextureOptions` +
`from_{rgba,bytes,file}_with_options` + `App::load_texture_with_options` +
`SamplerOptions`（filter / mipmap_filter / address / anisotropy / lod_min·max_clamp，
预设 `DEFAULT` / `TRILINEAR` / `PIXEL_ART`）+ `from_rgba_mips` 逐级上传 +
`decode_file` / `decode_bytes` 给自定义算法。

**不做**：`lod_bias`（wgpu `SamplerDescriptor` 没有该字段，只能靠 fragment 的
`textureSampleBias`，代价不成比例）；GPU 侧自动生成 mip（离屏目标留作开放问题）。
`anisotropy > 1` 要求 filter 全 Linear，与 Nearest 互斥，入口校验。

**不在 vireo 范围内**：贴图缩到过小仍然认不出时，调用方需要最小显示尺寸 / LOD 图标 /
SDF / 简化标记；vireo 只负责提供选择权。

---

### 构造器设计模式统一（2026-11-21）

**现状**：库里并存两种 fluent 描述符，且没有统一的终止符：

- 裸名派（创建期描述符）：`WindowDesc::new(..).transparent(true).frame_style(..)`；
- `with_` 前缀派（追加能力 / 逐帧选项）：`RenderTarget::from_texture_view(..).with_aa(..)`、
  `Thread::new().with_loop(..)`、`TextStyle::with_fill(..)`；
- 全库**没有** `*Builder` 类型，也**没有** `.build()`；消费方一律按值接收
  （`app.window(desc)` / `app.spawn(thread)`）。

**为什么还没做**：模式不统一本身不影响功能，而收口是破坏性 API 变更（或要留兼容别名），
得先有明确的统一规则再一次性改，否则只是又加一种风格。

**做之前需要**：

1. 定统一规则与命名边界（例如「创建期描述符用 `new` + 裸名；追加能力用 `with_*`；
   纯选项结构体一律公开字段 + `Default`」）；
2. 清点全部描述符与 setter：`WindowDesc` / `RenderTarget` / `Thread` / `Loop` /
   `TextStyle` / `Family` / 本次新增的 `TextureOptions` / `SamplerOptions`；
3. 决定是否给旧名留别名与 deprecation 周期（0.2.0 阶段可以考虑直接改）。

**临时约定**：本次纹理先按「公开字段 + `Default` + struct update」落地
（`TextureOptions` / `SamplerOptions`），不引入 `.build()`，避免新增第三种模式。
形状见上方「纹理缩小采样」条目。
