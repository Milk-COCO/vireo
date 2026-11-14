//! GPU 时间戳采样（`DrawTimings::gpu_secs` 的来源）。
//!
//! 用 `TIMESTAMP_QUERY` + `TIMESTAMP_QUERY_INSIDE_ENCODERS` 在每帧 encoder 的首尾各写一次
//! 时间戳，resolve 到 buffer 后异步读回。**读数滞后 1–2 帧**：读回不下发阻塞轮询
//! （`PollType::Poll`，非阻塞），所以既不给 CPU 加停顿，也不需要 `device.poll(Wait)`。
//!
//! 两个槽轮转：本帧写一个，下一帧收另一个。某个槽还在映射中时本帧**跳过采样**——
//! 宁可少一个样本，也不阻塞渲染循环。
//!
//! 部分后端（如低版本 GL）没有时间戳查询；`GpuTimer::new` 在 `supported == false` 时
//! 完全不建资源，所有方法退化为 no-op，`gpu_secs` 恒为 `None`。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use wgpu::{Buffer, BufferAddress, BufferUsages, CommandEncoder, Device, QueryType, Queue};

/// 槽数：本帧写一个、上一帧读一个，留 1 个缓冲位避免"想写时还在 map"。
const SLOTS: usize = 2;
/// 两个 `u64` 时间戳。
const BYTES: BufferAddress = 16;

pub(crate) struct GpuTimer {
    inner: Option<TimerInner>,
    last: Option<f64>,
}

struct TimerInner {
    query: wgpu::QuerySet,
    resolve: Buffer,
    slots: [Slot; SLOTS],
    /// 每个 tick 的纳秒数（`queue.get_timestamp_period()`）。
    period_ns: f32,
    /// 下一个要写的槽。
    next: usize,
    /// 已 `begin`、待 `end` 的槽（同一帧内）。
    in_flight: Option<usize>,
}

struct Slot {
    buf: Buffer,
    /// 已提交到 GPU 且尚未读回。
    submitted: bool,
    /// 已发起 `map_async`，回调置位后读取。`Some` = 读回进行中。
    mapping: Option<Arc<AtomicBool>>,
}

impl GpuTimer {
    pub(crate) fn new(device: &Device, queue: &Queue, supported: bool) -> Self {
        let mut timer = Self {
            inner: None,
            last: None,
        };
        if !supported {
            return timer;
        }
        let query = device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("vireo gpu timestamps"),
            ty: QueryType::Timestamp,
            count: 2,
        });
        let resolve = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vireo gpu timestamps resolve"),
            size: BYTES,
            usage: BufferUsages::QUERY_RESOLVE | BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback = || Slot {
            buf: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("vireo gpu timestamps readback"),
                size: BYTES,
                usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            submitted: false,
            mapping: None,
        };
        timer.inner = Some(TimerInner {
            query,
            resolve,
            slots: [readback(), readback()],
            period_ns: queue.get_timestamp_period(),
            next: 0,
            in_flight: None,
        });
        timer
    }

    /// 当前设备是否支持时间戳查询。
    pub(crate) fn supported(&self) -> bool {
        self.inner.is_some()
    }

    /// 最近一次**已完成**的采样（秒）。无样本时 `None`。
    pub(crate) fn last(&self) -> Option<f64> {
        self.last
    }

    /// 收集已完成的样本（每帧调一次，非阻塞）。
    pub(crate) fn poll(&mut self, device: &Device) {
        let Some(inner) = self.inner.as_mut() else {
            return;
        };
        // 1) 对"已提交、未在 map、且不是本帧要写的槽"发起异步映射。
        for (i, slot) in inner.slots.iter_mut().enumerate() {
            if i == inner.next || !slot.submitted || slot.mapping.is_some() {
                continue;
            }
            let flag = Arc::new(AtomicBool::new(false));
            let setter = flag.clone();
            slot.buf
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |res| {
                    if res.is_ok() {
                        setter.store(true, Ordering::Release);
                    }
                });
            slot.mapping = Some(flag);
        }
        // 2) 非阻塞轮询：让上面的回调有机会完成。
        let _ = device.poll(wgpu::PollType::Poll);
        // 3) 读取已完成的槽。
        let period_ns = inner.period_ns as f64;
        for slot in inner.slots.iter_mut() {
            let Some(flag) = slot.mapping.as_ref() else {
                continue;
            };
            if !flag.load(Ordering::Acquire) {
                continue;
            }
            let Ok(data) = slot.buf.slice(..).get_mapped_range() else {
                // 映射失败（设备丢失等）：放弃这次采样，下帧重试。
                slot.mapping = None;
                slot.submitted = false;
                continue;
            };
            let ticks: &[u64] = bytemuck::cast_slice(&data);
            if ticks.len() >= 2 {
                self.last = Some(ticks_to_secs(ticks[0], ticks[1], period_ns));
            }
            drop(data);
            slot.buf.unmap();
            slot.mapping = None;
            slot.submitted = false;
        }
    }

    /// 在 encoder 开头写开始时间戳（本帧不采样时返回 `false`）。
    pub(crate) fn begin(&mut self, encoder: &mut CommandEncoder) -> bool {
        let Some(inner) = self.inner.as_mut() else {
            return false;
        };
        let idx = inner.next;
        if inner.slots[idx].submitted || inner.slots[idx].mapping.is_some() {
            // 该槽还没读回：跳过本帧，避免覆盖正在映射的 buffer。
            return false;
        }
        encoder.write_timestamp(&inner.query, 0);
        inner.in_flight = Some(idx);
        true
    }

    /// 在 encoder 末尾写结束时间戳并 resolve / 拷贝到读回缓冲。
    pub(crate) fn end(&mut self, encoder: &mut CommandEncoder) {
        let Some(inner) = self.inner.as_mut() else {
            return;
        };
        let Some(idx) = inner.in_flight.take() else {
            return;
        };
        encoder.write_timestamp(&inner.query, 1);
        encoder.resolve_query_set(&inner.query, 0..2, &inner.resolve, 0);
        encoder.copy_buffer_to_buffer(&inner.resolve, 0, &inner.slots[idx].buf, 0, BYTES);
        inner.slots[idx].submitted = true;
        inner.next = (idx + 1) % SLOTS;
    }
}

/// `end_ticks - start_ticks` → 秒。时钟回绕（`end < start`）按 0 处理。
fn ticks_to_secs(start: u64, end: u64, period_ns: f64) -> f64 {
    end.saturating_sub(start) as f64 * period_ns / 1e9
}

#[cfg(test)]
mod tests {
    use super::ticks_to_secs;

    #[test]
    fn ticks_to_secs_converts_with_period() {
        // 1 tick = 1ns：1000 ticks = 1µs
        assert!((ticks_to_secs(0, 1000, 1.0) - 1e-6).abs() < 1e-12);
        // 常见桌面值：period ≈ 1.0（ns/tick）
        assert!((ticks_to_secs(5_000, 5_000 + 8_333_333, 1.0) - 0.008_333_333).abs() < 1e-9);
        // 回绕：按 0 处理，不出负数
        assert_eq!(ticks_to_secs(1000, 900, 1.0), 0.0);
    }

    /// 真 GPU：写时间戳 → resolve → 拷贝 → 异步读回，最终 `last()` 有值。
    #[test]
    #[ignore = "requires GPU; run with --ignored"]
    fn gpu_timer_samples_a_frame() {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let gpu = crate::gpu::GpuContext::new(&instance);
        if !gpu.gpu_timings_supported() {
            eprintln!("skipping: adapter has no TIMESTAMP_QUERY");
            return;
        }

        // 造一点 GPU 工作量，避免两个时间戳落在同一 tick 上（时长仍可能很小，不卡下限）。
        let work = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("timer test work"),
            size: 1 << 20,
            usage: wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let mut timer = gpu.gpu_timer.lock().unwrap();
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        assert!(timer.begin(&mut encoder), "第一帧应当能开始采样");
        encoder.clear_buffer(&work, 0, None);
        timer.end(&mut encoder);
        gpu.queue.submit([encoder.finish()]);

        for _ in 0..200 {
            timer.poll(&gpu.device);
            if timer.last().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let secs = timer.last().expect("时间戳样本应当读回");
        assert!(
            secs >= 0.0 && secs < 1.0,
            "GPU 时间应当在合理范围（0..1s），实际 {secs}"
        );
    }
}
