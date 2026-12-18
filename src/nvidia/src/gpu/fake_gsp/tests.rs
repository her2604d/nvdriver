//! The statuses asserted here are stock 580.178.04 CPU-RM's for the same wire input, checked against
//! the closed binary (`nv-kernel.o_binary`: `_nv000342rm` `GspMsgQueueReceiveStatus`, `_nv000343rm`
//! `GspMsgQueueSendCommand`, `_nv013989rm` `_kgspRpcSendMessage`, `_nv013893rm` `_issueRpcLarge`,
//! `_nv013982rm` `_kgspRpcDrainOneEvent`) and the open-gpu-kernel-modules 580.178.04 sources
//! (`src/nvidia/src/kernel/gpu/gsp/...`, `src/nvidia/src/kernel/vgpu/rpc.c`). What the model does
//! not cover is listed in docs/OFFLINE_TESTING.md.

use super::*;
use crate::gpu::gsp_rpc::{
    event, func, unpack_message, ContinuationSplitter, Error, MSG_ELEM_HEADER_BYTES,
    RPC_HEADER_BYTES,
};
use crate::gpu::gsp_transport::{
    recv_rpc, recv_rpc_reassembled, send_rpc, send_rpc_fragmented, wait_for_rm_init_done,
    RingIndices, GSP_CMDQ_SPACE_TIMEOUT_US, GSP_MSGQ_READ_ATTEMPTS,
};

fn legacy_rpc(function: u32, seq: u32, payload: &[u8]) -> RpcHeader {
    RpcHeader {
        rpc_result: 0,
        rpc_result_private: 0,
        ..RpcHeader::request(function, payload.len() as u32, seq, 0)
    }
}

#[test]
fn legacy_ring_send_recv_wraps_and_validates_checksum_and_sequence() {
    const PAGES: u32 = 8;
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut cmdq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 4 * MSG_PAGE_BYTES];
    for i in 0..40u32 {
        let payload = vec![i as u8; [16usize, 5000][(i % 2) as usize]];
        let seq = send_rpc(
            &mut gsp,
            &mut idx,
            0,
            &mut cmdq,
            &mut scratch,
            func::GSP_RM_CONTROL,
            &payload,
            0,
        )
        .unwrap();
        gsp.process(&cmdq);
        gsp.cmd_tail = gsp.cmd_head;
        gsp.reply(
            &mut msgq,
            &legacy_rpc(func::GSP_RM_CONTROL, seq, &payload),
            &payload,
        );
        let (rseq, rpc, len) = recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
            .unwrap()
            .unwrap();
        assert_eq!((rseq, rpc.sequence, len), (seq, seq, payload.len()));
        assert!(recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
            .unwrap()
            .is_none());
    }
    assert!(gsp.violations.is_empty(), "{:?}", gsp.violations);
    assert_eq!(gsp.requests.len(), 40);
    assert_eq!(gsp.msg_tail, gsp.msg_head);
}

/// One payload byte flipped: the element and RPC headers stay valid, so only the XOR checksum over
/// +0x00..total catches it. Stock `GspMsgQueueReceiveStatus` reads the element three times
/// (`nMaxRetries = 3`, message_queue_cpu.c:615), fails with `NV_ERR_INVALID_DATA` (`0x25`, :685-688),
/// and still marks the element consumed and advances its receive counter (:734, :772-782).
#[test]
fn legacy_ring_bad_checksum_is_read_three_times_then_consumed() {
    const PAGES: u32 = 4;
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 2 * MSG_PAGE_BYTES];
    let mut frame = vec![0u8; MSG_PAGE_BYTES];
    let rpc = legacy_rpc(func::GSP_RM_CONTROL, 0, &[1; 16]);
    let (total, _) = pack_message(&mut frame, 0, &rpc, &[1; 16]).unwrap();
    frame[MSG_ELEM_HEADER_BYTES + RPC_HEADER_BYTES] ^= 0x10; // first payload byte, +0x50
    assert_eq!(
        unpack_message(&frame[..total]).unwrap_err(),
        Error::BadChecksum
    );
    gsp.write_raw(&mut msgq, &frame[..total]);
    gsp.msg_seq = 1;
    assert_eq!(
        recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
        NvStatus(0x25)
    );
    assert_eq!(gsp.refreshes, GSP_MSGQ_READ_ATTEMPTS);
    assert_eq!((gsp.msg_tail, idx.rx_seq), (1, 1));
    assert!(recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .is_none());
    // The next element is numbered after the bad one and is received.
    gsp.reply(&mut msgq, &rpc, &[1; 16]);
    let (seq, _, len) = recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .unwrap();
    assert_eq!((seq, len, idx.rx_seq), (1, 16, 2));

    // A bad read that the next read no longer sees (the data was still in flight) succeeds on the
    // second read.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let good = frame[MSG_ELEM_HEADER_BYTES + RPC_HEADER_BYTES] ^ 0x10;
    gsp.write_raw(&mut msgq, &frame[..total]);
    gsp.repair_on_refresh = Some((2, MSG_ELEM_HEADER_BYTES + RPC_HEADER_BYTES, good));
    let (seq, _, len) = recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .unwrap();
    assert_eq!((seq, len, gsp.refreshes), (0, 16, 2));
    assert_eq!((gsp.msg_tail, idx.rx_seq), (1, 1));
}

/// Stock's receive-side `seqNum` check (message_queue_cpu.c:693-717): an element that is not the
/// next one is read three times and fails like a bad checksum, consumed; an older element that brings
/// the reads closer to the receive counter is skipped and earns one more read.
#[test]
fn legacy_ring_recv_checks_element_sequence() {
    const PAGES: u32 = 8;
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 2 * MSG_PAGE_BYTES];
    let rpc = legacy_rpc(func::GSP_RM_CONTROL, 0, &[2; 8]);

    // An element from the future: refused with 0x25, consumed, and the counter still advances.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    gsp.reply_numbered(&mut msgq, 5, &rpc, &[2; 8]);
    assert_eq!(
        recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
        NvStatus(0x25)
    );
    assert_eq!(gsp.refreshes, GSP_MSGQ_READ_ATTEMPTS);
    assert_eq!((gsp.msg_tail, idx.rx_seq), (1, 1));

    // A stale copy of an element already received sits before the next one: it is skipped and the
    // next element is returned.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    gsp.reply(&mut msgq, &rpc, &[2; 8]);
    recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .unwrap();
    gsp.reply_numbered(&mut msgq, 0, &rpc, &[2; 8]);
    gsp.reply(&mut msgq, &rpc, &[2; 8]);
    let (seq, _, _) = recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .unwrap();
    assert_eq!((seq, idx.rx_seq), (1, 2));
    assert_eq!(gsp.msg_tail, gsp.msg_head);

    // Only stale elements: each one that converges is skipped and earns a read; when the queue runs
    // dry the receive reports an empty queue and the counter stays.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    idx.rx_seq = 4;
    gsp.reply_numbered(&mut msgq, 1, &rpc, &[2; 8]);
    gsp.reply_numbered(&mut msgq, 2, &rpc, &[2; 8]);
    gsp.reply_numbered(&mut msgq, 3, &rpc, &[2; 8]);
    assert!(recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch)
        .unwrap()
        .is_none());
    assert_eq!((gsp.msg_tail, idx.rx_seq), (3, 4));

    // A stale element that does not bring the reads closer is not skipped: three reads in all and
    // it is consumed by the failure.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    idx.rx_seq = 4;
    gsp.reply_numbered(&mut msgq, 3, &rpc, &[2; 8]);
    gsp.reply_numbered(&mut msgq, 1, &rpc, &[2; 8]);
    assert_eq!(
        recv_rpc(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch).unwrap_err(),
        NvStatus(0x25)
    );
    assert_eq!(gsp.refreshes, 1 + GSP_MSGQ_READ_ATTEMPTS);
    assert_eq!((gsp.msg_tail, idx.rx_seq), (2, 5));
}

/// A full command ring: stock `GspMsgQueueSendCommand` waits up to 1 s for each element's space
/// (`_nv000343rm`, message_queue_cpu.c:522-547), then fails with `NV_ERR_BUSY_RETRY` (`0x03`,
/// :549-556) without publishing. Its queue counter (`txSeqNum`, the element's `seqNum`) advances only
/// on success (:588), but the RPC header's sequence was taken before the queue was tried
/// (kernel_gsp.c:405), so the next request goes out with the next element number and a skipped RPC
/// sequence. `_issueRpcLarge` hands its caller `NV_ERR_GENERIC` instead (rpc.c:2081, :2118).
#[test]
fn legacy_ring_full_waits_then_returns_busy_retry() {
    const PAGES: u32 = 4;
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut cmdq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 4 * MSG_PAGE_BYTES];
    let mut send = |gsp: &mut LegacyGsp, idx: &mut RingIndices, cmdq: &mut [u8]| {
        send_rpc(gsp, idx, 0, cmdq, &mut scratch, func::NOP, &[0; 8], 0)
    };
    for _ in 0..3 {
        send(&mut gsp, &mut idx, &mut cmdq).unwrap();
    }
    assert_eq!(
        send(&mut gsp, &mut idx, &mut cmdq).unwrap_err(),
        NvStatus(0x03)
    );
    assert_eq!(gsp.elapsed_us, u64::from(GSP_CMDQ_SPACE_TIMEOUT_US));
    assert_eq!((idx.next_seq, idx.tx_seq, idx.tx_head), (4, 3, 3));
    assert_eq!(gsp.cmd_head, 3);

    // GSP frees the ring half a second into the next wait: the send goes through, as the fourth
    // element (`seqNum` 3) carrying RPC sequence 4.
    gsp.drain_cmdq_at_us = Some(gsp.elapsed_us + 500_000);
    assert_eq!(send(&mut gsp, &mut idx, &mut cmdq).unwrap(), 4);
    assert_eq!(gsp.elapsed_us, 1_500_000);
    gsp.process(&cmdq);
    assert!(gsp.violations.is_empty(), "{:?}", gsp.violations);
    let seqs: Vec<(u32, u32)> = gsp
        .requests
        .iter()
        .map(|r| (r.seq_num, r.sequence))
        .collect();
    assert_eq!(seqs, [(3, 4)]);
    assert_eq!((idx.next_seq, idx.tx_seq), (5, 4));

    // The fragmented send reports the full ring as NV_ERR_GENERIC.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut scratch = vec![0u8; 4 * MSG_PAGE_BYTES];
    gsp.cmd_tail = 2; // one page free: the primary fits, the first continuation does not
    let payload = vec![7u8; 9000];
    assert_eq!(
        send_rpc_fragmented(
            &mut gsp,
            &mut idx,
            0,
            &mut cmdq,
            &mut scratch,
            func::GSP_RM_CONTROL,
            &payload,
            0,
            RPC_HEADER_BYTES + 3000,
        )
        .unwrap_err(),
        NvStatus(0xffff)
    );
    assert_eq!((idx.next_seq, idx.tx_seq), (2, 1));
    assert_eq!(gsp.elapsed_us, u64::from(GSP_CMDQ_SPACE_TIMEOUT_US));
}

#[test]
fn legacy_fragmented_send_and_reassembled_reply_with_faults() {
    const PAGES: u32 = 16;
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut cmdq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 4 * MSG_PAGE_BYTES];
    let payload: Vec<u8> = (0..9000u32).map(|i| i as u8).collect();
    let max_rpc = RPC_HEADER_BYTES + 3000;
    let (start, packets) = send_rpc_fragmented(
        &mut gsp,
        &mut idx,
        0,
        &mut cmdq,
        &mut scratch,
        func::GSP_RM_CONTROL,
        &payload,
        0,
        max_rpc,
    )
    .unwrap();
    assert_eq!((start, packets), (0, 3));
    gsp.cmd_head = idx.tx_head;
    gsp.process(&cmdq);
    assert!(gsp.violations.is_empty(), "{:?}", gsp.violations);
    let seen: Vec<u32> = gsp.requests.iter().map(|r| r.function).collect();
    assert_eq!(
        seen,
        [
            func::GSP_RM_CONTROL,
            func::CONTINUATION_RECORD,
            func::CONTINUATION_RECORD
        ]
    );

    // Reply split into primary + continuation records, reassembled by the driver.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let mut splitter =
        ContinuationSplitter::new(func::GSP_RM_CONTROL, &payload, 100, 0, max_rpc).unwrap();
    let mut reply_pages = Vec::new();
    while let Some((hdr, chunk)) = splitter.next_chunk() {
        let hdr = RpcHeader {
            rpc_result: 0,
            rpc_result_private: 0,
            ..hdr
        };
        reply_pages.push((hdr, chunk.to_vec()));
    }
    for (hdr, chunk) in &reply_pages {
        gsp.reply(&mut msgq, hdr, chunk);
    }
    let mut out = vec![0u8; payload.len()];
    let (status, got) = recv_rpc_reassembled(
        &mut gsp,
        &mut idx,
        0,
        &mut msgq,
        &mut scratch,
        func::GSP_RM_CONTROL,
        100,
        &mut out,
    )
    .unwrap();
    assert_eq!((status, got), (NvStatus(0), payload.len()));
    assert_eq!(out, payload);

    // Skipped continuation sequence: the first CONTINUATION_RECORD's RPC header sequence is
    // skipped; the elements' own seq_num stay consecutive. Stock _issueRpcLarge waits for
    // CONTINUATION_RECORD at the next sequence (rpc.c:2164-2171); a record with another RPC sequence
    // does not match (kernel_gsp.c:1814-1815), is logged as an unexpected event and dropped
    // (:1648-1658), and so is the record after it; the wait ends in NV_ERR_TIMEOUT (0x65,
    // :2473-2477) with every element consumed.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    for (i, (hdr, chunk)) in reply_pages.iter().enumerate() {
        let hdr = RpcHeader {
            sequence: if i == 1 {
                hdr.sequence + 5
            } else {
                hdr.sequence
            },
            ..*hdr
        };
        gsp.reply(&mut msgq, &hdr, chunk);
    }
    assert_eq!(
        recv_rpc_reassembled(
            &mut gsp,
            &mut idx,
            0,
            &mut msgq,
            &mut scratch,
            func::GSP_RM_CONTROL,
            100,
            &mut out
        )
        .unwrap_err(),
        NV_ERR_TIMEOUT
    );
    assert_eq!((gsp.msg_tail, idx.rx_seq), (gsp.msg_head, 3));

    // Reply cut short after the primary: timeout. Same status as stock, whose wait for the next
    // CONTINUATION_RECORD times out with NV_ERR_TIMEOUT (rpc.c:2171-2187, kernel_gsp.c:2473-2477);
    // master's recv_rpc_reassembled returns it as soon as the ring is empty.
    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    gsp.reply(&mut msgq, &reply_pages[0].0, &reply_pages[0].1);
    assert_eq!(
        recv_rpc_reassembled(
            &mut gsp,
            &mut idx,
            0,
            &mut msgq,
            &mut scratch,
            func::GSP_RM_CONTROL,
            100,
            &mut out
        )
        .unwrap_err(),
        NV_ERR_TIMEOUT
    );
}

/// Same statuses as stock: `kgspWaitForRmInitDone_IMPL` fails with `rpcRecvPoll`'s
/// `NV_ERR_TIMEOUT` when `GSP_INIT_DONE` never comes, and otherwise returns the event's
/// `rpc_result` (kernel_gsp.c:5266-5273). `0x57` is an arbitrary non-zero result.
#[test]
fn legacy_init_done_wait_times_out_and_reports_failure() {
    const PAGES: u32 = 4;
    let mut msgq = vec![0u8; PAGES as usize * MSG_PAGE_BYTES];
    let mut scratch = vec![0u8; 2 * MSG_PAGE_BYTES];

    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    assert_eq!(
        wait_for_rm_init_done(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch, 8).unwrap_err(),
        NV_ERR_TIMEOUT
    );

    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let hdr = legacy_rpc(event::GSP_INIT_DONE, 0, &[0; 8]);
    gsp.reply(&mut msgq, &hdr, &[0; 8]);
    wait_for_rm_init_done(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch, 8).unwrap();

    let mut gsp = LegacyGsp::new(PAGES);
    let mut idx = RingIndices::new(PAGES);
    let hdr = RpcHeader {
        rpc_result: 0x57,
        ..legacy_rpc(event::GSP_INIT_DONE, 0, &[0; 8])
    };
    gsp.reply(&mut msgq, &hdr, &[0; 8]);
    assert_eq!(
        wait_for_rm_init_done(&mut gsp, &mut idx, 0, &mut msgq, &mut scratch, 8).unwrap_err(),
        NvStatus(0x57)
    );
}
