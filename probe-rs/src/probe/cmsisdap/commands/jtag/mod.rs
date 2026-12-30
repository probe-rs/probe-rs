use bitvec::{bitvec, slice::BitSlice, vec::BitVec};

use crate::probe::{
    Batch, BatchExecutionError, DebugProbeError, JtagChainAccess, JtagChainState, JtagOp,
    JtagProbe, Results,
    cmsisdap::{
        CmsisDap,
        commands::jtag::sequence::{Sequence, SequenceRequest},
    },
    jtag::{Step, TapState, distribute_captures, tms_runs, walk_batch},
};

pub mod configure;
pub mod idcode;
pub mod sequence;

const MAX_SEQUENCE_BITS: usize = 64;
/// The sequence count of a `DAP_JTAG_Sequence` request is one byte.
const MAX_SEQUENCES: usize = u8::MAX as usize;

impl JtagChainAccess for CmsisDap {
    fn chain_state(&mut self) -> &mut JtagChainState {
        &mut self.jtag_state
    }

    fn chain_state_ref(&self) -> &JtagChainState {
        &self.jtag_state
    }
}

impl JtagProbe for CmsisDap {
    fn run_batch(
        &mut self,
        batch: &Batch<JtagOp, DebugProbeError>,
    ) -> Result<Results, BatchExecutionError<DebugProbeError>> {
        let start = self.jtag_state.tap_state;
        let (state, results) = self.run_jtag_batch(start, batch)?;
        self.jtag_state.tap_state = state;
        Ok(results)
    }

    fn configure_jtag(&mut self, skip_scan: bool) -> Result<(), DebugProbeError> {
        CmsisDap::configure_jtag(self, skip_scan)
    }
}

impl CmsisDap {
    fn run_jtag_batch(
        &mut self,
        start: TapState,
        batch: &Batch<JtagOp, DebugProbeError>,
    ) -> Result<(TapState, Results), BatchExecutionError<DebugProbeError>> {
        let failed = |error| BatchExecutionError::new_from_debug_probe(error, Results::new());
        let (state, requests) =
            encode_jtag_batch(self.packet_size - 1, start, batch).map_err(failed)?;
        let mut captured = BitVec::new();
        for request in requests {
            let response = self
                .send_jtag_sequences(request)
                .map_err(|error| failed(error.into()))?;
            captured.extend_from_bitslice(&response);
        }
        let results = distribute_captures(batch.iter(), &captured, Results::new())?;
        Ok((state, results))
    }
}

/// Encodes a batch that starts with the TAP in `start` into `DAP_JTAG_Sequence` requests that
/// each fit in `packet_size` bytes.
fn encode_jtag_batch(
    packet_size: u16,
    start: TapState,
    batch: &Batch<JtagOp, DebugProbeError>,
) -> Result<(TapState, Vec<SequenceRequest>), DebugProbeError> {
    let mut state = start;
    let mut buffer = JtagBuffer::new(packet_size);
    let mut requests = Vec::new();

    walk_batch(&mut state, batch, |step| match step {
        Step::Tms { path, tdi } => {
            for (tms, run_length) in tms_runs(path) {
                let data = BitVec::repeat(tdi, run_length);
                buffer.push_into(tms, &data, false, &mut requests)?;
            }
            Ok(())
        }
        Step::Shift {
            data,
            exit,
            capture,
        } => {
            let bit_count = data.len();
            let data_bits = if exit { bit_count - 1 } else { bit_count };
            let mut offset = 0;
            while offset < data_bits {
                let chunk = (data_bits - offset).min(MAX_SEQUENCE_BITS);
                let mut sequence_data = BitVec::new();
                for bit_index in 0..chunk {
                    sequence_data.push(data[offset + bit_index]);
                }
                buffer.push_into(false, &sequence_data, capture, &mut requests)?;
                offset += chunk;
            }
            if exit {
                let last_tdi = data[bit_count - 1];
                let sequence_data = bitvec![last_tdi as usize; 1];
                buffer.push_into(true, &sequence_data, capture, &mut requests)?;
            }
            Ok(())
        }
        Step::Clock { count, tms } => {
            let mut remaining = count as usize;
            while remaining > 0 {
                let chunk = remaining.min(MAX_SEQUENCE_BITS);
                let data = BitVec::repeat(false, chunk);
                buffer.push_into(tms, &data, false, &mut requests)?;
                remaining -= chunk;
            }
            Ok(())
        }
    })?;

    requests.extend(buffer.take_request()?);
    Ok((state, requests))
}

struct BufferedJtagSequence {
    tdo_capture: bool,
    tms: bool,
    data: BitVec,
}

impl BufferedJtagSequence {
    /// Returns the size of the sequence in bytes.
    fn size(&self) -> usize {
        1 + self.data.len().div_ceil(8)
    }

    fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

struct JtagBuffer {
    packet_size: usize,
    complete_bytes: usize,
    current_sequence: Option<BufferedJtagSequence>,
    complete_sequences: Vec<BufferedJtagSequence>,
}

impl JtagBuffer {
    fn new(packet_size: u16) -> Self {
        Self {
            packet_size: packet_size as usize,
            complete_bytes: 0,
            current_sequence: None,
            complete_sequences: Vec::with_capacity((packet_size as usize).min(MAX_SEQUENCES)),
        }
    }

    /// Pushes bits, coalescing into the open sequence when it fits and flushing into `requests`
    /// before exceeding `self.packet_size` bytes or `MAX_SEQUENCES` sequences.
    fn push_into(
        &mut self,
        tms: bool,
        data: &BitSlice,
        tdo_capture: bool,
        requests: &mut Vec<SequenceRequest>,
    ) -> Result<(), DebugProbeError> {
        let mut remaining = data;
        while !remaining.is_empty() {
            if let Some(seq) = &mut self.current_sequence
                && seq.tms == tms
                && seq.tdo_capture == tdo_capture
                && seq.data.len() < MAX_SEQUENCE_BITS
            {
                let take = remaining.len().min(MAX_SEQUENCE_BITS - seq.data.len());
                let grown_size = 1 + (seq.data.len() + take).div_ceil(8);
                if 1 + self.complete_bytes + grown_size <= self.packet_size {
                    seq.data.extend_from_bitslice(&remaining[..take]);
                    remaining = &remaining[take..];
                    continue;
                }
            }

            let take = remaining.len().min(MAX_SEQUENCE_BITS);
            let added_size = 1 + take.div_ceil(8);
            let current_bytes = self
                .current_sequence
                .as_ref()
                .map_or(0, BufferedJtagSequence::size);
            let sequences =
                self.complete_sequences.len() + usize::from(self.current_sequence.is_some());

            if sequences > 0
                && (sequences >= MAX_SEQUENCES
                    || 1 + self.complete_bytes + current_bytes + added_size > self.packet_size)
            {
                requests.extend(self.take_request()?);
            }

            if let Some(complete) = self.current_sequence.take() {
                self.complete_bytes += complete.size();
                self.complete_sequences.push(complete);
            }

            self.current_sequence = Some(BufferedJtagSequence {
                tdo_capture,
                tms,
                data: remaining[..take].to_bitvec(),
            });
            remaining = &remaining[take..];
        }
        Ok(())
    }

    /// Takes the buffered sequences as one request, if there are any.
    fn take_request(&mut self) -> Result<Option<SequenceRequest>, DebugProbeError> {
        if let Some(seq) = self.current_sequence.take()
            && !seq.is_empty()
        {
            self.complete_sequences.push(seq);
        }
        self.complete_bytes = 0;

        if self.complete_sequences.is_empty() {
            return Ok(None);
        }

        let sequences = self
            .complete_sequences
            .drain(..)
            .map(|s| {
                if s.tdo_capture {
                    Sequence::capture(s.tms, &s.data)
                } else {
                    Sequence::no_capture(s.tms, &s.data)
                }
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Some(SequenceRequest::new(sequences)?))
    }
}

#[cfg(test)]
pub(crate) mod decoder {
    use bitvec::order::Lsb0;
    use bitvec::view::BitView;

    pub(crate) fn decode_request(bytes: &[u8]) -> Vec<(bool, bool, bool)> {
        let mut triples = Vec::new();
        let sequence_count = bytes[0] as usize;
        let mut index = 1;
        for _ in 0..sequence_count {
            let info = bytes[index];
            index += 1;
            let tck_cycles = usize::from(if info & 0x3f == 0 { 64 } else { info & 0x3f });
            let tms = info & 0x40 != 0;
            let capture = info & 0x80 != 0;
            let byte_count = tck_cycles.div_ceil(8);
            let tdi_bits = bytes[index..index + byte_count].view_bits::<Lsb0>();
            for bit_index in 0..tck_cycles {
                triples.push((tms, tdi_bits[bit_index], capture));
            }
            index += byte_count;
        }
        triples
    }

    pub(crate) fn decode_requests(requests: &[Vec<u8>]) -> Vec<(bool, bool, bool)> {
        let mut triples = Vec::new();
        for request in requests {
            triples.extend(decode_request(request));
        }
        triples
    }
}

#[cfg(test)]
mod tests {
    use super::{JtagBuffer, MAX_SEQUENCE_BITS, MAX_SEQUENCES};
    use crate::probe::cmsisdap::commands::Request;
    use bitvec::vec::BitVec;

    /// Mixed sequence widths must never overflow `packet_size` or `MAX_SEQUENCES`.
    #[test]
    fn flushed_buffer_fits_packet() {
        for packet_size in [63u16, 64, 128, 256, 512, 1023, 1024] {
            for widths in [
                [MAX_SEQUENCE_BITS, MAX_SEQUENCE_BITS],
                [1, 1],
                [1, MAX_SEQUENCE_BITS],
                [32, MAX_SEQUENCE_BITS],
                [7, 13],
            ] {
                let mut buffer = JtagBuffer::new(packet_size);
                let mut requests = Vec::new();
                for i in 0..600 {
                    // Alternating TMS keeps each push a separate sequence.
                    let tms = i % 2 == 0;
                    let data = BitVec::repeat(tms, widths[i % 2]);
                    buffer
                        .push_into(tms, &data, i % 3 != 0, &mut requests)
                        .unwrap();
                }
                requests.extend(buffer.take_request().unwrap());

                for request in &requests {
                    let mut raw = vec![0u8; usize::from(packet_size)];
                    let written = request.to_bytes(&mut raw).unwrap();
                    assert!(
                        written <= usize::from(packet_size),
                        "{packet_size}-byte packet, widths {widths:?}: wrote {written}"
                    );
                    assert!((1..=MAX_SEQUENCES).contains(&usize::from(raw[0])));
                }
            }
        }
    }

    #[test]
    fn packs_tail_sequences_in_64_byte_hid_packet() {
        // 64-byte HID packet -> 63-byte JTAG payload: 1 count byte + 31 * 2 B = 63 B.
        let mut buffer = JtagBuffer::new(63);
        let mut requests = Vec::new();
        for i in 0..32 {
            let tms = i % 2 == 0;
            buffer
                .push_into(tms, &BitVec::repeat(tms, 1), false, &mut requests)
                .unwrap();
        }
        requests.extend(buffer.take_request().unwrap());

        assert_eq!(requests.len(), 2);
        let mut raw = [0u8; 63];
        assert_eq!(requests[0].to_bytes(&mut raw).unwrap(), 63);
        assert_eq!(raw[0], 31);
        assert_eq!(requests[1].to_bytes(&mut raw).unwrap(), 3);
        assert_eq!(raw[0], 1);
    }

    #[test]
    fn coalesces_255th_sequence_before_splitting() {
        let mut buffer = JtagBuffer::new(1023);
        let mut requests = Vec::new();
        for i in 0..254 {
            let tms = i % 2 == 0;
            buffer
                .push_into(tms, &BitVec::repeat(tms, 1), true, &mut requests)
                .unwrap();
        }
        for _ in 0..4 {
            buffer
                .push_into(true, &BitVec::repeat(true, 16), true, &mut requests)
                .unwrap();
        }
        assert!(requests.is_empty());

        buffer
            .push_into(false, &BitVec::repeat(false, 1), true, &mut requests)
            .unwrap();
        assert_eq!(requests.len(), 1);

        let mut raw = vec![0u8; 1023];
        assert_eq!(requests[0].to_bytes(&mut raw).unwrap(), 518);
        assert_eq!(usize::from(raw[0]), MAX_SEQUENCES);
        assert_eq!(raw[509], 0xC0);
        assert_eq!(&raw[510..518], &[0xFF; 8]);

        let second = buffer.take_request().unwrap().unwrap();
        assert_eq!(second.to_bytes(&mut raw).unwrap(), 3);
        assert_eq!(raw[0], 1);
    }
}

#[cfg(test)]
mod golden_tests {
    use super::decoder::decode_requests;
    use super::encode_jtag_batch;
    use crate::probe::BitSequence;
    use crate::probe::cmsisdap::commands::Request;
    use crate::probe::jtag::golden::{
        SHIFT_IR_ONE_TAP, SHIFT_IR_THREE_TAP, assert_triples_eq, build_ir_exchange,
        clock_in_every_stable_state, lowering_batch, move_literal, one_tap_params,
        three_tap_params,
    };
    use crate::probe::jtag::{JtagBatch, TapState};

    fn collect_cmsis_requests(
        packet_size: u16,
        start: TapState,
        batch: &JtagBatch,
    ) -> (TapState, Vec<Vec<u8>>) {
        let (state, requests) = encode_jtag_batch(packet_size, start, batch).unwrap();
        let requests = requests
            .iter()
            .map(|request| {
                let mut bytes = vec![0u8; usize::from(packet_size)];
                let length = request.to_bytes(&mut bytes).unwrap();
                bytes.truncate(length);
                bytes
            })
            .collect();
        (state, requests)
    }

    #[test]
    fn move_to_state_matches_golden() {
        const STABLE_STATES: [TapState; 6] = [
            TapState::TestLogicReset,
            TapState::RunTestIdle,
            TapState::ShiftIr,
            TapState::ShiftDr,
            TapState::PauseIr,
            TapState::PauseDr,
        ];

        for from in STABLE_STATES {
            for to in STABLE_STATES {
                if to == TapState::TestLogicReset {
                    continue;
                }
                let mut batch = JtagBatch::new();
                batch.enter(to);
                let (_, requests) = collect_cmsis_requests(64, from, &batch);
                let triples = decode_requests(&requests);
                let (tms, tdi, cap) = move_literal(from, to);
                assert_triples_eq(&triples, tms, tdi, cap);
            }
        }
    }

    #[test]
    fn shift_ir_matches_golden() {
        for (literal, params) in [
            (SHIFT_IR_ONE_TAP, one_tap_params()),
            (SHIFT_IR_THREE_TAP, three_tap_params()),
        ] {
            let mut batch = JtagBatch::new();
            batch.enter(TapState::ShiftIr);
            batch.exchange_no_capture(build_ir_exchange(params, 0b10110, 5));
            batch.enter(TapState::RunTestIdle);
            let (_, requests) = collect_cmsis_requests(64, TapState::TestLogicReset, &batch);
            let triples = decode_requests(&requests);
            assert_triples_eq(&triples, literal.0, literal.1, literal.2);
        }
    }

    #[test]
    fn a_captured_scan_captures_every_bit_including_the_exit_bit() {
        let mut batch = JtagBatch::new();
        batch.enter(TapState::ShiftDr);
        let _handle = batch.exchange(BitSequence::repeat(true, 41));
        batch.enter(TapState::RunTestIdle);
        let (_, requests) = collect_cmsis_requests(64, TapState::RunTestIdle, &batch);
        let triples = decode_requests(&requests);
        let captured: Vec<_> = triples.iter().map(|(_, _, capture)| *capture).collect();
        let mut expected = vec![false; 3];
        expected.extend([true; 41]);
        expected.extend([false; 2]);
        assert_eq!(captured, expected);
    }

    #[test]
    fn many_short_scans_split_at_the_sequence_limit() {
        // Each scan alternates TMS a few times, so the sequences are short and a 1024-byte
        // packet would hold more of them than a request can count.
        let mut batch = JtagBatch::new();
        for _ in 0..300 {
            batch.enter(TapState::ShiftDr);
            batch.exchange_no_capture(BitSequence::from_u64(2, 0b01));
            batch.enter(TapState::RunTestIdle);
        }
        let (_, requests) = collect_cmsis_requests(1024, TapState::RunTestIdle, &batch);
        assert!(requests.len() > 1);
        assert_eq!(
            decode_requests(&requests),
            lowering_batch(TapState::RunTestIdle, &batch)
        );
    }

    #[test]
    fn an_empty_exchange_matches_golden() {
        let mut batch = JtagBatch::new();
        batch.enter(TapState::ShiftDr);
        batch.exchange_no_capture(BitSequence::new());
        batch.enter(TapState::RunTestIdle);
        let (_, requests) = collect_cmsis_requests(64, TapState::RunTestIdle, &batch);
        assert_eq!(
            decode_requests(&requests),
            lowering_batch(TapState::RunTestIdle, &batch)
        );
    }

    #[test]
    fn clocks_match_the_bitbang_lowering() {
        let batch = clock_in_every_stable_state();
        let (_, requests) = collect_cmsis_requests(64, TapState::RunTestIdle, &batch);
        assert_eq!(
            decode_requests(&requests),
            lowering_batch(TapState::RunTestIdle, &batch)
        );
    }

    #[test]
    fn large_exchange_crosses_packet_boundary() {
        let mut batch = JtagBatch::new();
        batch.enter(TapState::ShiftDr);
        batch.exchange_no_capture(BitSequence::repeat(false, 4096));
        let (state, requests) = collect_cmsis_requests(64, TapState::TestLogicReset, &batch);
        assert_eq!(state, TapState::ShiftDr);
        assert!(requests.len() > 1);
    }
}
