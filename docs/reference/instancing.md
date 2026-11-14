# 实例化参考

> 面向 vireo 使用者：三条实例化路径分别是什么、什么时候走哪条、怎么写、有哪些坑。
> 材质侧契约见 [material.md](material.md)，渐变见 [gradient.md](gradient.md)。

vireo 的形状不走"每个形状一套顶点"。同一帧里大量重复/相似的图元由 `DrawBatch` 记录成
**实例**，提交时按状态合并成尽量少的 draw call。实例化有三条路径，由 `DrawBatch.sdf_feather`
和调用的 API 共同决定。

## 1. 三条路径

| 路径 | 触发条件 | 数据 | 边缘 | 合并能力 |
|---|---|---|---|---|
| **SDF 实例** | `sdf_feather = Some(f)`（`DrawBatch::new()` 默认 `Some(1.0)`） | 共享 unit quad（`QuadVertex` 8B）+ 每实例 `InstanceData` 112B，顶点着色器按 `instance_index` 从 storage 拉取 | shader 里按精确 SDF 距离逐像素求覆盖度，**抗锯齿与形状本身无关** | 跨参数合并：同状态实例合批；`merge_instance_states` 可按状态重排 |
| **几何模板实例** | `sdf_feather = None`（`clear_sdf_feather()`） | 模板顶点 `GeoVertex` 16B（每个形状参数一份）+ 每实例 `GeoInstance` 56B | 几何三角形，**没有 SDF 边缘**；要平滑得靠 MSAA/SSAA | 同形状参数共享模板；`merge_geo_templates` 可把同模板实例并成 1 个 draw |
| **粒子** | `draw_particles(batch, &pool)` | 共享 unit quad + 每实例 `ParticleInstance` 152B（spawn 参数全烘焙） | 极简片元（tex × color） | 整池一次推送、一条合并命令 |

选择建议：

- **默认用 SDF 实例**。描边、圆/椭圆/圆角、弧、渐变都只有 SDF 路径能精确画；大量同参数图元
  本来就会合并成很少的 draw。
- **几何模板实例**用于"简单几何 + 大量重复 + 不需要 SDF 边缘"的场景（贴图四边形、纯色方块）。
  它的价值是模板只生成一次，后续实例只是 56B 的数据。
- **粒子**只在确实需要"上万短命精灵、CPU 零更新"时用（见 [particle 示例]）。

## 2. SDF 实例

`DrawBatch` 上的便捷方法（全部走 SDF 实例；几何模式下会自动回落几何路径）：

| 类别 | 方法 |
|---|---|
| 填充 | `instance_rectangle` / `instance_rounded_rect` / `instance_circle` / `instance_ellipse` / `instance_polygon` / `instance_triangle` / `instance_sector` |
| 线 | `instance_line` / `instance_line_chain` / `instance_line_chain_colors` |
| 描边 | `instance_rect_outline` / `instance_rounded_rect_outline` / `instance_circle_outline` / `instance_ellipse_outline` / `instance_polygon_outline` / `instance_triangle_outline` / `instance_sector_outline` |
| 弧线 | `instance_arc`（只有弧，不含半径） |

任意形状走统一入口（`draw_instance_shape` / `instance_shape` 与 `draw_shape` 同义：都按
`sdf_feather` 决定落 SDF 还是几何模板）：

```rust
let opts = ShapeOverride::new().color(RED).uv_rect(0.25, 0.25, 0.75, 0.75);
batch.instance_shape(&Shape::Circle { pos, r: 16.0 }, opts);
// 或自由函数：draw_instance_shape(batch, &shape, opts);
```

**按次切换路径**用 `ShapeOverride`，不动 batch 状态：

```rust
draw_circle(&mut b, pos, 16.0, Some(WHITE));                 // 跟随 batch（默认 SDF）
draw_shape(&mut b, &shape, ShapeOverride::new().geometry());  // 这次走几何模板
draw_shape(&mut b, &shape, ShapeOverride::new().sdf(1.0));   // 这次走 SDF
```

每个实例的字段（`InstanceData`）：包围盒、uv 区间、颜色、SDF 参数、`transform_index`、
渐变索引。所以**位置/颜色/贴图都不进合并键**——同参数、不同位置/颜色的图元天然同批。

uv 子矩形用 `set_uv(u0, v0, u1, v1)`（持续）或 `ShapeOverride::uv_rect(..)`（仅本次）；
`set_uv` 小于 (0,0)-(1,1) 时只采样贴图的一角，适合把多张图打进一张 atlas。

## 3. 几何模板实例

```rust
let mut b = DrawBatch::new();
b.clear_sdf_feather();            // ← 必须显式：默认是 SDF
b.set_texture(Some(&atlas));
for (pos, uv) in tiles {
    b.set_uv(uv.0, uv.1, uv.2, uv.3);   // 只影响实例，不进模板
    draw_rectangle(&mut b, pos, 32.0, 32.0, Some(WHITE));
}
```

要点：

- **模板 key 只含形状参数**（宽高、半径、点数……）。同参数 → 同模板；位置/颜色/贴图/uv
  都在实例里。
- **uv 只进实例**（`GeoInstance.uv_rect`）。同一张贴图的多个 uv 子矩形因此能合批成
  1 个 draw——把大图切成小片绘制不会让 draw call 变多。
- **模板顶点 uv 是归一化值**（0..1）：这是给自定义顶点着色器看的，不是纹理 uv。

### 自定义顶点着色器的契约

用 `create_material_with_vertex_shader(fragment, vertex, ShapeVertexLayout::GeoInstance)` 时，
顶点属性必须按下面的契约声明：

```wgsl
struct TemplateVertex {
    @location(0) position: vec2<f32>,
    @location(1) uv: vec2<f32>,        // 模板局部归一化值（0..1）
};
struct GeoInstanceInput {
    @location(2) color: vec4<f32>,
    @location(3) @interpolate(flat) transform_index: u32,
    @location(4) uv_rect: vec4<f32>,   // 实例的纹理 uv 区间
};
```

要贴图就自己还原 uv：

```wgsl
out.uv = mix(instance.uv_rect.xy, instance.uv_rect.zw, vertex.uv);
```

不声明 `@location(4)` 也能编译（wgpu 允许未使用的顶点属性），但 uv 子矩形会失效——只在
`uv_rect == (0,0,1,1)` 时看不出问题。

## 4. 合并与顺序

`DrawBatch` 上三个独立开关，代价都是"同 batch 内的层叠顺序不再保留"：

| 字段 | 作用 | 什么时候开 |
|---|---|---|
| `preserve_order` | `false` 时按 `(材质, blend, 模板, 绑定组…)` 重排段 | 图元互不重叠/层叠无关时 |
| `merge_instance_states` | 把 SDF 实例按绘制状态重排，使同状态实例物理连续 | 交替材质/blend 的 SDF 实例很多时 |
| `merge_geo_templates` | 把几何实例按模板分组，draw call 数 = 模板种类数 | 几何路径实例多且模板种类少时 |

```rust
b.preserve_order = false;
b.merge_geo_templates = true;
```

## 5. 自定义材质的布局选择

`ShapeVertexLayout` 决定管线怎么读顶点，**必须与实际绘制的路径一致**：

| 布局 | 顶点数据 | 适用 |
|---|---|---|
| `Mesh` | `Vertex` 68B | 直接 push 顶点的用户绘制、Area 全屏 quad |
| `SdfInstance` | `QuadVertex` 8B + `InstanceData` storage | 默认 SDF 实例路径 |
| `GeoInstance` | `GeoVertex` 16B + `GeoInstance` 56B | 几何模板实例路径 |
| `Particle` | `QuadVertex` 8B + `ParticleInstance` 152B | 粒子；**不支持自定义 VS**（会烘焙成 mesh） |

声明了某个布局的 custom VS 只在该路径生效：其它路径的形状会在记录期被**跳过并 warn-once**
（不回落 mesh，避免"悄悄换一套语义"）。所以自定义 VS 要么同时只画一条路径，要么对每条路径
各建一个材质。

## 6. 观测

```rust
let s = batch.shape_stats();
// mesh_vertices / sdf_instances / geo_instances / geo_templates
// / geo_template_vertices / particles

win.last_draw_calls();   // 上一帧真实 draw_indexed 次数（离屏画布同名）
```

`geo_templates` 增长说明形状参数太分散（每个不同宽高都会各建一个模板）；`last_draw_calls`
与实例数不成比例时，检查是否被材质/贴图/模板切开了。

## 7. 常见坑

- **默认是 SDF**。想走几何模板必须显式 `clear_sdf_feather()`（或单次
  `ShapeOverride::geometry()`），不能靠"不调用 setter"。
- **`draw_*` 与 `instance_*` 等价**：都按 `sdf_feather` 路由；区别只是 `instance_*` 直接
  给实例参数、不经过 `Shape` 枚举。想强制某条路径用 `ShapeOverride::sdf(..)` / `::geometry()`。
- **几何路径没有 SDF 边缘**。MSAA 打开时三角形边缘才平滑；SSAA 是整帧超采样。
- **模板顶点 uv 是归一化的**。自定义 geo VS 忘了 `mix(uv_rect, ..)` 时，默认 uv 下一切正常，
  一旦用 uv 子矩形就错位。
- **`merge_*` 会改变层叠顺序**。重叠图元需要顺序正确时保持 `preserve_order = true` 且不合并。
- **描边命名的语义**：`_outline` 是"填充图形的边界"（`draw_sector_outline` = 弧 + 两条半径），
  `draw_arc` 才是纯弧；`draw_circle_outline` 是整环。
- **粒子不受 `set_uv` 影响**（每个粒子自带 uv 区间）；custom VS 材质下粒子会烘焙成 mesh。
- **`Texture::from_rgba` 的非法参数会 `assert!`**（宽高为 0 / 缓冲不足是调用方编程错误）。

[particle 示例]: https://github.com/Milk-COCO/vireo/blob/master/examples/particle_burst.rs
