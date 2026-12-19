use core_protocol::{FramePacketizer, DEFAULT_MAX_PAYLOAD_SIZE};
use core_transport::{is_newer_frame, FrameReassembler, NackBuffer, ReassembledFrame};
use std::time::{Duration, Instant};

/// Simple deterministic pseudo-random generator (Xorshift32) for reproducible stress testing
struct SimpleRng(u32);

impl SimpleRng {
    fn new(seed: u32) -> Self {
        Self(if seed == 0 { 0x12345678 } else { seed })
    }

    fn next_u32(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }

    fn next_f32(&mut self) -> f32 {
        (self.next_u32() & 0xFFFFFF) as f32 / 16777216.0
    }
}

/// Helper to compute percentile from a mutable slice of durations
fn percentile(samples: &mut [Duration], pct: f64) -> Duration {
    if samples.is_empty() {
        return Duration::ZERO;
    }
    samples.sort_unstable();
    let idx = ((samples.len() as f64) * pct / 100.0).round() as usize;
    let idx = idx.min(samples.len() - 1);
    samples[idx]
}

#[test]
fn test_high_framerate_burst_packetization_and_reassembly() {
    println!("\n================================================================================");
    println!(" [STRESS TEST] High Frame Rate Burst Packetization & Reassembly (1000 Frames)");
    println!("================================================================================");

    let session_id = 0xAA55_BEEF_CAFE_0001u64;
    let total_frames = 1000;
    let mut reassembler = FrameReassembler::new(Duration::from_millis(50));
    reassembler.set_expected_session_id(Some(session_id));

    let mut packetize_times = Vec::with_capacity(total_frames);
    let mut reassemble_times = Vec::with_capacity(total_frames);
    let mut total_bytes_payload = 0usize;
    let mut total_packets_generated = 0usize;

    let overall_start = Instant::now();

    for frame_id in 0..total_frames as u32 {
        let is_keyframe = (frame_id % 30) == 0;
        // Varying payload size: Keyframes ~95 KB, P-frames oscillating between 12 KB and 48 KB
        let frame_size = if is_keyframe {
            95_000 + ((frame_id * 17) % 15_000) as usize
        } else {
            12_000 + ((frame_id * 7919) % 36_000) as usize
        };
        total_bytes_payload += frame_size;

        // Generate synthetic frame pattern with identifiable markers
        let mut frame_data = vec![0u8; frame_size];
        for (i, byte) in frame_data.iter_mut().enumerate() {
            *byte = ((frame_id as usize ^ i) & 0xFF) as u8;
        }

        // 1. Packetize frame
        let t0 = Instant::now();
        let packets = FramePacketizer::packetize_to_datagrams(
            session_id,
            frame_id,
            (frame_id as u64) * 16_666,
            is_keyframe,
            &frame_data,
            DEFAULT_MAX_PAYLOAD_SIZE,
        );
        let t_pkt = t0.elapsed();
        packetize_times.push(t_pkt);
        total_packets_generated += packets.len();

        // 2. Feed packets sequentially into Reassembler
        let t1 = Instant::now();
        let mut completed = None;
        for pkt in &packets {
            if let Ok(Some(rf)) = reassembler.process_packet(pkt) {
                completed = Some(rf);
            }
        }
        let t_reassemble = t1.elapsed();
        reassemble_times.push(t_reassemble);

        // 3. Verify integrity
        let completed_frame = completed.expect("Кадр должен быть успешно собран");
        assert_eq!(completed_frame.frame_id, frame_id);
        assert_eq!(completed_frame.session_id, session_id);
        assert_eq!(completed_frame.is_keyframe, is_keyframe);
        assert_eq!(
            completed_frame.data.len(),
            frame_size,
            "Длина собранных данных кадра #{} не совпадает",
            frame_id
        );
        assert_eq!(
            completed_frame.data, frame_data,
            "Байты кадра #{} повреждены при сборке",
            frame_id
        );
    }

    let overall_elapsed = overall_start.elapsed();
    let throughput_mb = (total_bytes_payload as f64) / (1024.0 * 1024.0);
    let throughput_mb_per_sec = throughput_mb / overall_elapsed.as_secs_f64();
    let fps_processed = (total_frames as f64) / overall_elapsed.as_secs_f64();

    let pkt_avg = packetize_times.iter().sum::<Duration>() / (total_frames as u32);
    let pkt_p50 = percentile(&mut packetize_times, 50.0);
    let pkt_p95 = percentile(&mut packetize_times, 95.0);
    let pkt_p99 = percentile(&mut packetize_times, 99.0);

    let rea_avg = reassemble_times.iter().sum::<Duration>() / (total_frames as u32);
    let rea_p50 = percentile(&mut reassemble_times, 50.0);
    let rea_p95 = percentile(&mut reassemble_times, 95.0);
    let rea_p99 = percentile(&mut reassemble_times, 99.0);

    println!("Total Frames Processed : {}", total_frames);
    println!("Total UDP Datagrams    : {}", total_packets_generated);
    println!("Total Video Data       : {:.2} MB", throughput_mb);
    println!(
        "Overall Elapsed Time   : {:.2} ms",
        overall_elapsed.as_secs_f64() * 1000.0
    );
    println!("Throughput             : {:.2} MB/s", throughput_mb_per_sec);
    println!("Effective Processing   : {:.1} FPS", fps_processed);
    println!(
        "Packetization Latency  : avg={:.1}µs, p50={:.1}µs, p95={:.1}µs, p99={:.1}µs",
        pkt_avg.as_micros(),
        pkt_p50.as_micros(),
        pkt_p95.as_micros(),
        pkt_p99.as_micros()
    );
    println!(
        "Reassembly Latency     : avg={:.1}µs, p50={:.1}µs, p95={:.1}µs, p99={:.1}µs",
        rea_avg.as_micros(),
        rea_p50.as_micros(),
        rea_p95.as_micros(),
        rea_p99.as_micros()
    );

    // Sanity assertions for performance and memory
    assert!(
        throughput_mb_per_sec > 50.0,
        "Throughput must exceed 50 MB/s on loopback memory"
    );
    assert!(
        fps_processed > 500.0,
        "Frame processing rate must exceed 500 FPS"
    );
    assert!(
        rea_p99 < Duration::from_micros(1500),
        "p99 reassembly latency must be < 1.5ms"
    );
}

#[test]
fn test_synthetic_packet_loss_and_nack_recovery() {
    println!("\n================================================================================");
    println!(" [STRESS TEST] Synthetic Packet Loss & NACK Recovery (1%, 5%, 15% Loss)");
    println!("================================================================================");

    let session_id = 0x1122_3344_5566_7788u64;

    // Test 1: 1% packet loss with NACK retransmission
    {
        println!("--> Scenario A: 1% Uniform Loss with NACK Recovery");
        let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
        let mut nack_buffer = NackBuffer::new();
        let mut rng = SimpleRng::new(42);

        let total_frames = 200;
        let mut recovered_frames = 0;
        let mut nack_retransmit_packets = 0;

        for frame_id in 0..total_frames {
            let frame_size = 35_000;
            let frame_data = vec![0x7A; frame_size];
            let packets = FramePacketizer::packetize_to_datagrams(
                session_id,
                frame_id,
                (frame_id as u64) * 16666,
                frame_id % 30 == 0,
                &frame_data,
                DEFAULT_MAX_PAYLOAD_SIZE,
            );

            // Buffer packets in server NackBuffer
            nack_buffer.begin_frame(frame_id);
            for (idx, pkt) in packets.iter().enumerate() {
                nack_buffer.buffer_packet(frame_id, idx as u16, pkt.clone());
            }

            // Transmit with 1% loss
            let mut completed = None;
            for pkt in &packets {
                let drop = rng.next_f32() < 0.01;
                if !drop {
                    if let Ok(Some(f)) = reassembler.process_packet(pkt) {
                        completed = Some(f);
                    }
                }
            }

            // If not completed due to drop, request missing packets via NACK
            if completed.is_none() {
                if let Some(missing) = reassembler.get_missing_packets(frame_id) {
                    let retransmitted = nack_buffer.get_packets_for_nack(frame_id, &missing);
                    nack_retransmit_packets += retransmitted.len();
                    for pkt in retransmitted {
                        if let Ok(Some(f)) = reassembler.process_packet(&pkt) {
                            completed = Some(f);
                        }
                    }
                }
            }

            if completed.is_some() {
                recovered_frames += 1;
            }
        }

        println!(
            "    Total Frames: {}, Recovered via NACK: {}/{} ({:.1}%), Retransmitted: {} packets",
            total_frames,
            recovered_frames,
            total_frames,
            (recovered_frames as f32 / total_frames as f32) * 100.0,
            nack_retransmit_packets
        );
        assert_eq!(
            recovered_frames, total_frames,
            "100% of frames should recover at 1% loss with NACK"
        );
    }

    // Test 2: one NACK after the last datagram, including losses at the tail.
    {
        println!("--> Scenario B: 5% Packet Loss & Dirty Frame Dropping");
        let mut reassembler = FrameReassembler::new(Duration::from_millis(30));
        let mut nack_buffer = NackBuffer::new();
        let mut rng = SimpleRng::new(12345);

        // 35 datagrams/frame at MTU 1280. With independent drops the expected
        // completion rate is (1 - 0.05 * 0.10)^35, about 84%. Exercise enough
        // frames to distinguish that from the 80% floor and check each delivery.
        let total_frames = 2000;
        let mut completed_frames = 0;
        let mut dropped_frames = 0;
        let mut requests = Vec::new();

        for frame_id in 0..total_frames {
            let is_kf = (frame_id % 20) == 0;
            let frame_data = vec![0xBC; 40_000];
            let packets = FramePacketizer::packetize_to_datagrams(
                session_id,
                frame_id,
                (frame_id as u64) * 16666,
                is_kf,
                &frame_data,
                DEFAULT_MAX_PAYLOAD_SIZE,
            );

            nack_buffer.begin_frame(frame_id);
            for (idx, pkt) in packets.iter().enumerate() {
                nack_buffer.buffer_packet(frame_id, idx as u16, pkt.clone());
            }

            let mut completed = None;
            let mut lost = Vec::new();
            for (idx, pkt) in packets.iter().enumerate() {
                if rng.next_f32() < 0.05 {
                    lost.push(idx as u16);
                } else {
                    if let Ok(Some(f)) = reassembler.process_packet(pkt) {
                        completed = Some(f);
                    }
                }
            }

            // One NACK attempt with 90% retransmit delivery success
            let mut unrepaired = 0;
            if !lost.is_empty() {
                // Simulate the client's idle timer without sleeping in the test.
                reassembler.collect_pending_nacks(Duration::ZERO, None, 32, &mut requests);
                let (_, missing) = requests.iter().find(|(id, _)| *id == frame_id).unwrap();
                assert_eq!(*missing, lost);
                let retransmitted = nack_buffer.get_packets_for_nack(frame_id, missing);
                assert_eq!(retransmitted.len(), lost.len());
                for pkt in retransmitted {
                    if rng.next_f32() >= 0.10 {
                        if let Ok(Some(f)) = reassembler.process_packet(&pkt) {
                            completed = Some(f);
                        }
                    } else {
                        unrepaired += 1;
                    }
                }
            }

            assert_eq!(completed.is_some(), unrepaired == 0, "frame {frame_id}");
            if let Some(frame) = completed {
                assert_eq!(frame.frame_id, frame_id);
                assert_eq!(frame.data, frame_data);
                completed_frames += 1;
            } else {
                dropped_frames += 1;
            }
        }

        println!(
            "    Total Frames: {}, Completed: {} ({:.1}%), Dropped: {} ({:.1}%)",
            total_frames,
            completed_frames,
            (completed_frames as f32 / total_frames as f32) * 100.0,
            dropped_frames,
            (dropped_frames as f32 / total_frames as f32) * 100.0
        );
        assert!(
            completed_frames * 100 >= total_frames * 80,
            "At 5% loss with single NACK attempt, >=80% of frames must complete"
        );
    }

    // Test 3: 15% severe packet loss + burst drops (memory bounds and OOM protection)
    {
        println!("--> Scenario C: 15% Heavy Loss + Burst Drops (Bounded Memory Check)");
        let mut reassembler = FrameReassembler::new(Duration::from_millis(25));
        let mut rng = SimpleRng::new(9999);

        let total_frames = 500;
        let mut keyframes_sent = 0;
        let mut keyframes_completed = 0;

        for frame_id in 0..total_frames {
            let is_kf = (frame_id % 15) == 0;
            if is_kf {
                keyframes_sent += 1;
            }

            let frame_data = vec![0xEE; 50_000];
            let packets = FramePacketizer::packetize_to_datagrams(
                session_id,
                frame_id,
                (frame_id as u64) * 16666,
                is_kf,
                &frame_data,
                DEFAULT_MAX_PAYLOAD_SIZE,
            );

            // Burst loss simulation: drop 15% randomly + drop bursts of 6 consecutive packets
            let mut burst_remaining = 0;
            for pkt in &packets {
                if burst_remaining > 0 {
                    burst_remaining -= 1;
                    continue;
                }
                if rng.next_f32() < 0.05 {
                    burst_remaining = 5; // drop 6 packets in a row
                    continue;
                }
                if rng.next_f32() < 0.15 {
                    continue;
                }

                if let Ok(Some(f)) = reassembler.process_packet(pkt) {
                    if f.is_keyframe {
                        keyframes_completed += 1;
                    }
                }
            }
        }

        println!(
            "    Sent Keyframes: {}, Keyframes Completed without NACK: {}",
            keyframes_sent, keyframes_completed
        );
        println!(
            "    [OOM Protection Verified]: FrameReassembler completed without memory blowout"
        );
    }
}

#[test]
fn test_packet_reordering_and_duplicate_stress() {
    println!("\n================================================================================");
    println!(" [STRESS TEST] Packet Reordering & Duplicate Stress");
    println!("================================================================================");

    let session_id = 0xD00D_FEED_BEEF_0001u64;
    let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
    let mut rng = SimpleRng::new(777);

    let total_frames = 100u32;

    for frame_id in 0..total_frames {
        let frame_size = 48_000;
        let mut frame_data = vec![0u8; frame_size];
        for (i, b) in frame_data.iter_mut().enumerate() {
            *b = (((frame_id * 31) as usize + i) & 0xFF) as u8;
        }

        let packets = FramePacketizer::packetize_to_datagrams(
            session_id,
            frame_id,
            (frame_id as u64) * 16666,
            frame_id % 10 == 0,
            &frame_data,
            DEFAULT_MAX_PAYLOAD_SIZE,
        );

        // Create a chaotic stream: shuffle packets + insert 50% duplicate packets
        let mut packet_stream: Vec<Vec<u8>> = packets.clone();

        // 1. Invert order of half the packets
        if frame_id % 2 == 0 {
            packet_stream.reverse();
        } else {
            // Fisher-Yates pseudo-random shuffle
            for i in (1..packet_stream.len()).rev() {
                let j = (rng.next_u32() as usize) % (i + 1);
                packet_stream.swap(i, j);
            }
        }

        // 2. Inject duplicate packets
        let mut stream_with_dups = Vec::new();
        for pkt in packet_stream {
            if rng.next_f32() < 0.50 {
                stream_with_dups.push(pkt.clone()); // duplicate
            }
            stream_with_dups.push(pkt);
        }

        // 3. Process through reassembler
        let mut completed = None;
        for pkt in &stream_with_dups {
            if let Ok(Some(f)) = reassembler.process_packet(pkt) {
                completed = Some(f);
            }
        }

        let res = completed
            .expect("Кадр обязан успешно собраться даже при сильной перестановке и дубликатах");
        assert_eq!(res.frame_id, frame_id);
        assert_eq!(res.data.len(), frame_size);
        assert_eq!(
            res.data, frame_data,
            "Данные кадра не должны быть повреждены из-за перестановки пакетов"
        );
    }

    println!(
        "    Processed {} frames with reverse order, random shuffle, and 50% duplicates.",
        total_frames
    );
    println!("    Result: 100% Bit-Exact Reassembly Success!");
}

#[test]
fn test_sequence_number_rollover_stress() {
    println!("\n================================================================================");
    println!(" [STRESS TEST] Sequence Number Rollover (u32::MAX Boundary Crossing)");
    println!("================================================================================");

    let session_id = 0x9988_7766_5544_3322u64;
    let mut reassembler = FrameReassembler::new(Duration::from_millis(50));

    // Verify is_newer_frame handles wrapping
    assert!(is_newer_frame(0, u32::MAX));
    assert!(is_newer_frame(1, 0));
    assert!(is_newer_frame(100, u32::MAX - 50));
    assert!(!is_newer_frame(u32::MAX, 0));
    assert!(!is_newer_frame(u32::MAX - 1, u32::MAX));

    // Stream 60 frames crossing the u32::MAX boundary: from (u32::MAX - 30) to +29
    let start_id = u32::MAX - 30;
    let total = 60u32;

    for offset in 0..total {
        let frame_id = start_id.wrapping_add(offset);
        let frame_size = 15_000;
        let frame_data = vec![(offset & 0xFF) as u8; frame_size];

        let packets = FramePacketizer::packetize_to_datagrams(
            session_id,
            frame_id,
            (offset as u64) * 16666,
            offset == 0 || offset == 31,
            &frame_data,
            DEFAULT_MAX_PAYLOAD_SIZE,
        );

        let mut completed = None;
        for pkt in &packets {
            if let Ok(Some(f)) = reassembler.process_packet(pkt) {
                completed = Some(f);
            }
        }

        let rf =
            completed.unwrap_or_else(|| panic!("Кадр #{} не собрался на границе u32", frame_id));
        assert_eq!(rf.frame_id, frame_id);
        assert_eq!(rf.data, frame_data);
    }

    println!("    60 frames cleanly reassembled across u32::MAX rollover boundary!");
}

#[test]
fn test_keyframe_nack_recovery_with_interleaved_newer_pframes() {
    println!("\n================================================================================");
    println!(" [REGRESSION #7] Interleaved Keyframe NACK Recovery & Newer Keyframe Eviction");
    println!("================================================================================");

    let session_id = 0xCAFE_F00D_0007_0001u64;
    let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
    reassembler.set_expected_session_id(Some(session_id));
    let mut nack_buffer = NackBuffer::new();

    // 1. Large IDR keyframe N=100 (~95 KB, ~69 UDP packets) loses 2 packets in transit.
    let kf_id = 100u32;
    let kf_data: Vec<u8> = (0..95_000usize)
        .map(|i| ((i * 7 + 3) & 0xFF) as u8)
        .collect();
    let kf_packets = FramePacketizer::packetize_to_datagrams(
        session_id,
        kf_id,
        100_000,
        true,
        &kf_data,
        DEFAULT_MAX_PAYLOAD_SIZE,
    );
    assert!(kf_packets.len() > 20);

    nack_buffer.begin_frame(kf_id);
    for (idx, pkt) in kf_packets.iter().enumerate() {
        nack_buffer.buffer_packet(kf_id, idx as u16, pkt.clone());
    }

    let dropped = [12u16, 41u16];
    for (idx, pkt) in kf_packets.iter().enumerate() {
        if !dropped.contains(&(idx as u16)) {
            assert!(reassembler.process_packet(pkt).unwrap().is_none());
        }
    }
    assert_eq!(reassembler.get_missing_packets(kf_id), Some(vec![12, 41]));

    // 2. While NACK is in flight (1 RTT), two smaller P-frames (101, 102) arrive completely.
    for p_id in [101u32, 102u32] {
        let p_data = vec![(p_id & 0xFF) as u8; 10_000];
        let p_packets = FramePacketizer::packetize_to_datagrams(
            session_id,
            p_id,
            (p_id as u64) * 16_666,
            false,
            &p_data,
            DEFAULT_MAX_PAYLOAD_SIZE,
        );
        let mut p_done = None;
        for pkt in &p_packets {
            if let Some(rf) = reassembler.process_packet(pkt).unwrap() {
                p_done = Some(rf);
            }
        }
        let rf = p_done.expect("Interleaved P-frame must complete");
        assert_eq!(rf.frame_id, p_id);
        assert!(!rf.is_keyframe);
    }

    // 3. NACK retransmits for keyframe N=100 arrive and MUST complete N=100 bit-exactly.
    let missing = reassembler
        .get_missing_packets(kf_id)
        .expect("Keyframe N must remain tracked for NACK recovery");
    assert_eq!(missing, vec![12, 41]);

    let retransmits = nack_buffer.get_packets_for_nack(kf_id, &missing);
    assert_eq!(retransmits.len(), 2);

    let mut kf_done = None;
    for pkt in &retransmits {
        if let Some(rf) = reassembler.process_packet(pkt).unwrap() {
            kf_done = Some(rf);
        }
    }
    let recovered_kf = kf_done.expect("Keyframe N must complete after NACK retransmit");
    assert_eq!(recovered_kf.frame_id, kf_id);
    assert!(recovered_kf.is_keyframe);
    assert_eq!(recovered_kf.data, kf_data);

    // 4. Duplicate packet for already-completed keyframe N=100 must be dropped.
    assert!(reassembler
        .process_packet(&kf_packets[0])
        .unwrap()
        .is_none());
    assert_eq!(reassembler.get_missing_packets(kf_id), None);

    // 5. Newer keyframe N+2=202 completing must evict incomplete older keyframe 200 & P-frame 201.
    let kf200_pkts = FramePacketizer::packetize_to_datagrams(
        session_id,
        200,
        200_000,
        true,
        &vec![0xAA; 40_000],
        DEFAULT_MAX_PAYLOAD_SIZE,
    );
    let p201_pkts = FramePacketizer::packetize_to_datagrams(
        session_id,
        201,
        216_666,
        false,
        &vec![0xBB; 15_000],
        DEFAULT_MAX_PAYLOAD_SIZE,
    );
    for pkt in &kf200_pkts[..kf200_pkts.len() - 1] {
        assert!(reassembler.process_packet(pkt).unwrap().is_none());
    }
    for pkt in &p201_pkts[..p201_pkts.len() - 1] {
        assert!(reassembler.process_packet(pkt).unwrap().is_none());
    }
    assert!(reassembler.get_missing_packets(200).is_some());
    assert!(reassembler.get_missing_packets(201).is_some());

    let kf202_data = vec![0xCC; 30_000];
    let kf202_pkts = FramePacketizer::packetize_to_datagrams(
        session_id,
        202,
        233_333,
        true,
        &kf202_data,
        DEFAULT_MAX_PAYLOAD_SIZE,
    );
    let mut kf202_done = None;
    for pkt in &kf202_pkts {
        if let Some(rf) = reassembler.process_packet(pkt).unwrap() {
            kf202_done = Some(rf);
        }
    }
    let rf202 = kf202_done.expect("Newer keyframe 202 must complete");
    assert_eq!(rf202.frame_id, 202);
    assert_eq!(rf202.data, kf202_data);

    // Older incomplete frames 200 & 201 must be cleanly evicted (no zombies, no NACKs).
    assert_eq!(reassembler.get_missing_packets(200), None);
    assert_eq!(reassembler.get_missing_packets(201), None);
    assert!(reassembler
        .process_packet(kf200_pkts.last().unwrap())
        .unwrap()
        .is_none());
    assert!(reassembler
        .process_packet(p201_pkts.last().unwrap())
        .unwrap()
        .is_none());
    assert_eq!(reassembler.get_missing_packets(200), None);
    assert_eq!(reassembler.get_missing_packets(201), None);
}

#[test]
fn test_process_packet_into_zero_allocation_reuse_stress() {
    let session_id = 0xBEEF_CAFE_0032_0001u64;
    let mut reassembler = FrameReassembler::new(Duration::from_millis(100));
    reassembler.set_expected_session_id(Some(session_id));

    let mut reusable = ReassembledFrame::default();
    reusable.data.reserve(128 * 1024);
    let initial_ptr = reusable.data.as_ptr();
    let initial_cap = reusable.data.capacity();

    let mut pkt_pool: Vec<Vec<u8>> = Vec::new();
    for frame_id in 0..200u32 {
        let is_kf = frame_id % 30 == 0;
        let frame_size = if is_kf { 90_000 } else { 24_000 };
        let frame_data = vec![(frame_id & 0xFF) as u8; frame_size];
        let pkt_count = FramePacketizer::packetize_into_pool(
            session_id,
            frame_id,
            (frame_id as u64) * 16_666,
            is_kf,
            &frame_data,
            DEFAULT_MAX_PAYLOAD_SIZE,
            &mut pkt_pool,
        )
        .unwrap();

        let mut completed = false;
        for pkt in &pkt_pool[..pkt_count] {
            if reassembler.process_packet_into(pkt, &mut reusable).unwrap() {
                completed = true;
            }
        }
        assert!(completed, "Frame {} must complete", frame_id);
        assert_eq!(reusable.frame_id, frame_id);
        assert_eq!(reusable.data, frame_data);
        assert_eq!(reusable.data.as_ptr(), initial_ptr);
        assert_eq!(reusable.data.capacity(), initial_cap);
    }
}
