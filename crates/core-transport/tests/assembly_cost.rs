use core_protocol::FramePacketizer;
use core_transport::FrameReassembler;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
    time::{Duration, Instant},
};

struct Counter;
static CALLS: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
#[global_allocator]
static ALLOC: Counter = Counter;
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            CALLS.fetch_add(1, Relaxed);
            PEAK.fetch_max(
                LIVE.fetch_add(layout.size(), Relaxed) + layout.size(),
                Relaxed,
            );
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let ptr = unsafe { System.realloc(ptr, layout, size) };
        if !ptr.is_null() {
            CALLS.fetch_add(1, Relaxed);
            LIVE.fetch_sub(layout.size(), Relaxed);
            PEAK.fetch_max(LIVE.fetch_add(size, Relaxed) + size, Relaxed);
        }
        ptr
    }
}
#[test]
fn mixed_assembly() {
    for recycle in [false, true] {
        let mut r = FrameReassembler::new(Duration::from_millis(100));
        let mut times = Vec::with_capacity(100);
        let mut calls = 0;
        let mut peak = 0;
        let mut buffers = std::collections::VecDeque::with_capacity(4);
        for id in 0..110 {
            let size = if id % 2 == 0 { 90 * 1024 } else { 512 * 1024 };
            let packets =
                FramePacketizer::packetize_to_datagrams(7, id, 0, id == 0, &vec![1; size], 1160);
            let start = CALLS.load(Relaxed);
            let baseline = LIVE.load(Relaxed);
            PEAK.store(baseline, Relaxed);
            let now = Instant::now();
            let frame = packets
                .iter()
                .find_map(|packet| r.process_packet(packet).unwrap())
                .unwrap();
            let elapsed = now.elapsed();
            assert_eq!(frame.data.len(), size);
            if id >= 10 {
                times.push(elapsed);
                calls += CALLS.load(Relaxed) - start;
                peak = peak.max(PEAK.load(Relaxed).saturating_sub(baseline));
            }
            buffers.push_back(frame.data);
            if buffers.len() > 2 {
                let buf = buffers.pop_front().unwrap();
                if recycle {
                    r.recycle_frame_buffer(buf);
                }
            }
        }
        times.sort();
        if recycle {
            assert!(calls < 100, "unexpected heap allocations {calls}");
        }
        println!(
            "recycle={recycle} calls={calls} p95={:?} peak_extra={peak}",
            times[94]
        );
    }
}
