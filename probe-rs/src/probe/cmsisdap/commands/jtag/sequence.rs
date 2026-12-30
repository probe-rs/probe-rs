/// Implementation of the DAP_JTAG_SEQUENCE command
use super::super::{CmsisDapError, CommandId, Request, SendError, Status};

use bitvec::prelude::*;

#[derive(Clone, Copy, Debug)]
pub struct Sequence {
    /// Number of TCK cycles: 1..64 (64 encoded as 0)
    tck_cycles: u8,

    /// TDO capture
    tdo_capture: bool,

    /// TMS value
    tms: bool,

    /// Data to generate on TDI
    data: [u8; 8],
}

impl Sequence {
    /// Create a JTAG sequence, optionally capturing TDO.
    ///
    /// # Args
    ///
    /// * `tck_cycles` - The number of cycles to clock out `data` bits on TDI
    /// * `tck_capture` - Whether the probe should capture TDO
    /// * `tms` - Whether TMS should be held high or low
    /// * `tdi` - The TDI bits to clock out
    pub(crate) fn new(
        tck_cycles: u8,
        tdo_capture: bool,
        tms: bool,
        tdi: [u8; 8],
    ) -> Result<Self, CmsisDapError> {
        assert!(
            tck_cycles > 0 && tck_cycles <= 64,
            "tck_cycles = {tck_cycles}, but expected [1,64]"
        );

        Ok(Self {
            tck_cycles,
            tdo_capture,
            tms,
            data: tdi,
        })
    }

    /// Create a JTAG sequence, capturing TDO.
    /// The number of TCK cycles is determined by the `tdi` len.
    ///
    /// # Args
    ///
    /// * `tms` - Whether TMS should be held high or low
    /// * `tdi` - The TDI bits to clock out
    pub(crate) fn capture(tms: bool, tdi: &BitSlice) -> Result<Self, CmsisDapError> {
        Self::new_from_bitslice(tms, tdi, true)
    }

    /// Create a JTAG sequence, *without* capturing TDO.
    /// The number of TCK cycles is determined by the `tdi` len.
    ///
    /// # Args
    ///
    /// * `tms` - Whether TMS should be held high or low
    /// * `tdi` - The TDI bits to clock out
    pub(crate) fn no_capture(tms: bool, tdi: &BitSlice) -> Result<Self, CmsisDapError> {
        Self::new_from_bitslice(tms, tdi, false)
    }

    fn new_from_bitslice(
        tms: bool,
        tdi: &BitSlice,
        tdo_capture: bool,
    ) -> Result<Self, CmsisDapError> {
        let tck_cycles = tdi.len();

        Self::new(
            tck_cycles as u8,
            tdo_capture,
            tms,
            tdi.load_le::<u64>().to_le_bytes(),
        )
    }
}

#[derive(Clone, Debug)]
pub struct SequenceRequest {
    sequences: Vec<Sequence>,
}

impl SequenceRequest {
    pub(crate) fn new(sequences: Vec<Sequence>) -> Result<Self, CmsisDapError> {
        assert!(
            !sequences.is_empty() && sequences.len() <= (u8::MAX as usize),
            "sequences.len() == {}, but expected [1,255]",
            sequences.len()
        );
        Ok(SequenceRequest { sequences })
    }
}

impl Request for SequenceRequest {
    fn command(&self) -> CommandId {
        CommandId::JtagSequence
    }

    type Response = SequenceResponse;

    /*
    | BYTE | BYTE **********| BYTE *********| BYTE ****|
    > 0x14 | Sequence Count | Sequence Info | TDI Data |
    |******|****************|///////////////|//////////|
     */
    fn to_bytes(&self, buffer: &mut [u8]) -> Result<usize, SendError> {
        let mut transfer_len_bytes = 0;
        buffer[transfer_len_bytes] = self.sequences.len() as u8;
        transfer_len_bytes += 1;

        self.sequences.iter().for_each(|&sequence| {
            // Clock pulse count has been checked by Sequence::new
            let tck_cycles = sequence.tck_cycles;

            let mut sequence_info = 0;
            sequence_info |= if tck_cycles == 64 { 0 } else { tck_cycles };
            sequence_info |= (sequence.tms as u8) << 6;
            sequence_info |= (sequence.tdo_capture as u8) << 7;
            buffer[transfer_len_bytes] = sequence_info;
            transfer_len_bytes += 1;

            let byte_count = tck_cycles.div_ceil(8) as usize;
            buffer[transfer_len_bytes..][..byte_count]
                .copy_from_slice(&sequence.data[..byte_count]);
            transfer_len_bytes += byte_count;
        });
        Ok(transfer_len_bytes)
    }

    fn parse_response(&self, buffer: &[u8]) -> Result<Self::Response, SendError> {
        let Some(&status) = buffer.first() else {
            return Err(SendError::NotEnoughData);
        };
        let status = Status::from_byte(status)?;

        let mut bits = BitVec::new();
        // An error reply carries no TDO data, even when capture was requested.
        if status != Status::DapOk {
            return Ok(SequenceResponse(status, bits));
        }

        let mut received_len_bytes = 1;

        for sequence in self
            .sequences
            .iter()
            .filter(|sequence| sequence.tdo_capture)
        {
            // Clock pulse count has been checked by Sequence::new
            let tck_cycles = sequence.tck_cycles as usize;

            let byte_count = tck_cycles.div_ceil(8);

            if buffer.len() < received_len_bytes + byte_count {
                return Err(SendError::NotEnoughData);
            }

            let bytes = &buffer[received_len_bytes..][..byte_count];
            bits.extend_from_bitslice(&bytes.view_bits::<Lsb0>()[..tck_cycles]);
            received_len_bytes += byte_count;
        }

        Ok(SequenceResponse(status, bits))
    }
}

#[derive(Debug)]
pub struct SequenceResponse(pub(crate) Status, pub(crate) BitVec);

#[cfg(test)]
mod tests {
    use super::{Sequence, SequenceRequest};
    use crate::probe::cmsisdap::{
        CmsisDap,
        commands::{
            CmsisDapDevice, CmsisDapError, CommandId, Request, RequestError, SendError, Status,
            fake::{FakeProbe, Reply, standard_reply},
            jtag::configure::ConfigureRequest,
        },
    };
    use bitvec::bits;

    #[test]
    fn error_reply_without_tdo_data_is_reported_as_dap_error() {
        let probe = FakeProbe::shared(64, |command| {
            if command[0] == CommandId::JtagSequence.id() {
                Reply::Now(vec![CommandId::JtagSequence.id(), Status::DapError as u8])
            } else {
                standard_reply(command, 64, 4)
            }
        });
        let mut dap = CmsisDap::new_from_device(CmsisDapDevice::Fake(probe.clone())).unwrap();
        let sent_before = probe.lock().unwrap().sent.len();

        let seq = Sequence::capture(false, bits![1; 16]).unwrap();
        let request = SequenceRequest::new(vec![seq]).unwrap();
        let err = dap.send_jtag_sequences(request).unwrap_err();

        assert!(matches!(
            err,
            CmsisDapError::ErrorResponse(RequestError::JtagSequence { .. })
        ));
        // A clean DAP_ERROR must not trigger resynchronisation rounds.
        assert_eq!(probe.lock().unwrap().sent.len(), sent_before + 1);
    }

    #[test]
    fn empty_reply_payload_returns_not_enough_data() {
        let seq = Sequence::capture(false, bits![0; 8]).unwrap();
        let seq_req = SequenceRequest::new(vec![seq]).unwrap();
        assert!(matches!(
            seq_req.parse_response(&[]),
            Err(SendError::NotEnoughData)
        ));

        let cfg_req = ConfigureRequest::new(vec![5]).unwrap();
        assert!(matches!(
            cfg_req.parse_response(&[]),
            Err(SendError::NotEnoughData)
        ));
    }
}
