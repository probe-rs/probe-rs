//! CMSIS-DAP probe implementation.
mod arm;
mod cmsis_swd;
mod commands;
mod tcp;
mod tools;

pub use commands::{VendorCommandId, general::info::Capabilities};

use crate::{
    CoreStatus,
    architecture::{
        arm::{
            ArmCommunicationInterface, ArmDebugInterface, ArmError, DapError, SwoAccess, SwoConfig,
            SwoMode,
            dp::{Abort, Ctrl, DpRegister, DpRegisterAddress},
            sequences::ArmDebugSequence,
            swo::poll_interval_from_buf_size,
        },
        riscv::{
            communication_interface::{RiscvError, RiscvInterfaceBuilder},
            dtm::jtag_dtm::JtagDtmBuilder,
        },
        xtensa::communication_interface::{
            XtensaCommunicationInterface, XtensaDebugInterfaceState, XtensaError,
        },
    },
    probe::{
        CjtagActivation, DebugProbe, DebugProbeError, DebugProbeSelector, JtagChain,
        JtagChainAccess, JtagChainState, ProbeFactory, ResetLine, WireProtocol,
        cmsisdap::{
            arm::CmsisDapTransport,
            commands::{
                CmsisDapError, RequestError, SendError,
                general::info::{
                    CapabilitiesCommand, CherryDapCjtagCommand, FirmwareVersionCommand,
                    PacketCountCommand, PacketSizeCommand, ProductFirmwareVersionCommand,
                    ProductIdCommand, SWOTraceBufferSizeCommand, SerialNumberCommand,
                    TargetBoardNameCommand, TargetBoardVendorCommand, TargetDeviceNameCommand,
                    TargetDeviceVendorCommand, VendorCommand,
                },
            },
        },
        swd::SwdProbe,
    },
};

use commands::{
    CmsisDapDevice, Status,
    general::{
        connect::{ConnectRequest, ConnectResponse},
        disconnect::{DisconnectRequest, DisconnectResponse},
        host_status::{HostStatusRequest, HostStatusResponse},
        reset::{ResetRequest, ResetResponse},
    },
    jtag::{
        configure::ConfigureRequest as JtagConfigureRequest,
        sequence::{
            Sequence as JtagSequence, SequenceRequest as JtagSequenceRequest,
            SequenceResponse as JtagSequenceResponse,
        },
    },
    swd,
    swj::{
        clock::SWJClockRequest,
        pins::{SWJPinsRequestBuilder, SWJPinsResponse},
        sequence::{SequenceRequest, SequenceResponse},
    },
    swo,
    transfer::{Ack, TransferRequest, configure::ConfigureRequest, write_abort::WriteAbortRequest},
};
use probe_rs_target::ScanChainElement;

use std::{sync::Arc, time::Duration};

use bitvec::prelude::*;

use super::common::{ScanChainError, extract_idcodes, extract_ir_lengths};

/// A factory for creating [`CmsisDap`] probes.
#[derive(Debug)]
pub struct CmsisDapFactory;

impl std::fmt::Display for CmsisDapFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CMSIS-DAP")
    }
}

impl ProbeFactory for CmsisDapFactory {
    fn open(&self, selector: &DebugProbeSelector) -> Result<Box<dyn DebugProbe>, DebugProbeError> {
        let (device, product) = match tcp_address(selector) {
            Some(address) => (
                CmsisDapDevice::Tcp {
                    device: tcp::TcpDevice::connect(address).map_err(|error| {
                        DebugProbeError::ProbeCouldNotBeCreated(
                            CmsisDapError::TcpConnect(error).into(),
                        )
                    })?,
                    // Large enough for the packet size query; the reply to it replaces this.
                    max_packet_size: 1024,
                    timeout: commands::DEFAULT_USB_TIMEOUT,
                },
                None,
            ),
            None => tools::open_device_from_selector(selector)?,
        };

        let mut dap = CmsisDap::new_from_device(device)?;
        if let Some(product) = &product
            && tools::loses_pipelined_replies(product)
        {
            if tools::firmware_update_helps(product) {
                tracing::warn!(
                    "{product}: this firmware loses replies to parallel requests. \
                     probe-rs sends one request at a time. Update the firmware for faster transfers."
                );
            }
            dap.packet_count = 1;
        }
        if let Some(product) = &product {
            dap.detect_cjtag(product)?;
        }

        Ok(DebugProbe::into_probe(Box::new(dap)))
    }

    fn list_probes(&self) -> Vec<crate::probe::list::ProbeListItem> {
        tools::list_cmsisdap_devices()
    }

    fn list_probes_filtered(
        &self,
        selector: Option<&DebugProbeSelector>,
    ) -> Vec<crate::probe::list::ProbeListItem> {
        // A TCP probe cannot be enumerated, so list it when the selector names one.
        if let Some(selector) = selector
            && let Some(address) = tcp_address(selector)
        {
            return vec![crate::probe::list::ProbeListItem::accessible(
                crate::probe::DebugProbeInfo {
                    identifier: "CMSIS-DAP TCP".to_string(),
                    transport: crate::probe::ProbeTransport::Tcp(crate::probe::TcpAddress {
                        driver: tcp::DRIVER.to_string(),
                        address: address.to_string(),
                    }),
                    probe_factory: &Self,
                },
            )];
        }
        self.list_probes()
            .into_iter()
            .filter(|probe| selector.is_none_or(|s| s.matches_probe(&probe.info)))
            .collect()
    }
}

/// The address of the TCP probe a selector names, if it names one: `tcp://cmsis-dap@ADDRESS`, or
/// the deprecated placeholder `0000:0001:ADDRESS`, which logs a warning.
fn tcp_address(selector: &DebugProbeSelector) -> Option<&str> {
    match selector {
        DebugProbeSelector::Tcp(address) if address.driver == tcp::DRIVER => {
            Some(address.address.as_str())
        }
        DebugProbeSelector::Usb(selector)
            if (selector.vendor_id, selector.product_id) == (tcp::TCP_VID, tcp::TCP_PID) =>
        {
            selector
                .serial_number
                .as_deref()
                .filter(|address| !address.is_empty())
                .inspect(|address| {
                    tracing::warn!(
                        "The probe selector `{selector}` is deprecated, use `tcp://{}@{address}`",
                        tcp::DRIVER
                    );
                })
        }
        _ => None,
    }
}

/// A CMSIS-DAP probe.
///
/// Reach one by downcasting [`Probe::driver_mut`](crate::probe::Probe::driver_mut) on an opened
/// probe, or [`Session::driver_mut`](crate::Session::driver_mut) on an attached one.
pub struct CmsisDap {
    device: CmsisDapDevice,
    _hw_version: u8,
    _jtag_version: u8,
    protocol: Option<WireProtocol>,

    packet_size: u16,
    packet_count: u8,
    capabilities: Capabilities,
    /// Whether `DAP_Connect` takes the cJTAG port. See [`Self::detect_cjtag`].
    cjtag_implemented: bool,
    swo_buffer_size: Option<usize>,
    swo_active: bool,
    swo_streaming: bool,
    connected: bool,

    /// Speed in kHz
    speed_khz: u32,

    transfer_wait_retry: u16,

    jtag_state: JtagChainState,
    reset_line: ResetLine,

    /// Whether the probe got the scan chain with `DAP_JTAG_Configure` since it connected.
    /// `DAP_Transfer` over JTAG needs it.
    jtag_configured: bool,

    /// The last value written to DP SELECT. Its DP bank decides what DP address 0x4 reaches.
    dp_select: u32,
}

impl std::fmt::Debug for CmsisDap {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.debug_struct("CmsisDap")
            .field("protocol", &self.protocol)
            .field("packet_size", &self.packet_size)
            .field("packet_count", &self.packet_count)
            .field("capabilities", &self.capabilities)
            .field("swo_buffer_size", &self.swo_buffer_size)
            .field("swo_active", &self.swo_active)
            .field("swo_streaming", &self.swo_streaming)
            .field("speed_khz", &self.speed_khz)
            .finish()
    }
}

/// Times the opening sequence is restarted while the probe is still answering with replies it owes
/// from an earlier session.
const MAX_OPEN_ATTEMPTS: usize = 8;

/// How long the probe has to stay silent before its backlog counts as drained, once one has been
/// seen. Only paid on the recovery path.
const BACKLOG_IDLE: Duration = Duration::from_millis(100);

/// What `new_from_device` asks the probe about itself.
struct ProbeInfo {
    packet_size: u16,
    packet_count: u8,
    capabilities: Capabilities,
    swo_buffer_size: Option<usize>,
}

impl CmsisDap {
    fn new_from_device(mut device: CmsisDapDevice) -> Result<Self, DebugProbeError> {
        // Discard anything left in buffer, as otherwise
        // we'll get out of sync between requests and responses.
        device.drain();

        // A probe that still owes replies from an earlier session answers the start of this one
        // with the previous one's data. Drain properly, prompt out what it is holding, and ask
        // again for as long as the answers look like they belong to someone else.
        let mut info = Self::read_probe_info(&mut device);
        for _ in 1..MAX_OPEN_ATTEMPTS {
            if !matches!(&info, Err(e) if commands::reply_is_not_ours(e)) {
                break;
            }

            device.drain_idle_for(BACKLOG_IDLE);
            device.resynchronise();
            info = Self::read_probe_info(&mut device);
        }

        let ProbeInfo {
            packet_size,
            packet_count,
            capabilities: caps,
            swo_buffer_size,
        } = info?;
        // Only now that the answers are known to be the probe's own.
        device.set_packet_size(packet_size.into());

        Ok(Self {
            device,
            _hw_version: 0,
            _jtag_version: 0,
            protocol: None,
            packet_count,
            packet_size,
            capabilities: caps,
            cjtag_implemented: false,
            swo_buffer_size,
            swo_active: false,
            swo_streaming: false,
            connected: false,
            speed_khz: 1_000,
            transfer_wait_retry: 0,
            jtag_state: JtagChainState::default(),
            reset_line: ResetLine::default(),
            jtag_configured: false,
            dp_select: 0,
        })
    }

    fn read_probe_info(device: &mut CmsisDapDevice) -> Result<ProbeInfo, CmsisDapError> {
        let packet_size = commands::send_command_once(device, &PacketSizeCommand {})?;
        tracing::debug!("Probe packet size is {}", packet_size);

        let packet_count = commands::send_command_once(device, &PacketCountCommand {})?;
        tracing::debug!("Probe buffers {} packets", packet_count);

        let capabilities: Capabilities =
            commands::send_command_once(device, &CapabilitiesCommand {})?;
        tracing::debug!("Detected probe capabilities: {:?}", capabilities);

        let mut swo_buffer_size = None;
        if capabilities.swo_uart_implemented || capabilities.swo_manchester_implemented {
            let swo_size = commands::send_command_once(device, &SWOTraceBufferSizeCommand {})?;
            swo_buffer_size = Some(swo_size as usize);
            tracing::debug!("Probe SWO buffer size: {}", swo_size);
        }

        // Nothing above can tell its own answer from one the probe still owed. Every `DAP_Info`
        // sub-command shares command ID 0x00 and the reply does not say which one it answers, so
        // a stale packet count reads as a capability mask and the probe comes out not supporting
        // SWD. A command with a different ID does say: if anything was queued ahead of it, its
        // reply arrives under the wrong ID, and everything read above came from the backlog.
        commands::ignore_unknown_command(commands::send_command_once(
            device,
            &HostStatusRequest::connected(false),
        ))?;

        Ok(ProbeInfo {
            packet_size,
            packet_count,
            capabilities,
            swo_buffer_size,
        })
    }

    /// Finds out whether the probe takes cJTAG, which is not part of CMSIS-DAP.
    ///
    /// The CherryDAP firmware announces it in a capability bit that CMSIS-DAP reserves. The bit
    /// counts only on a probe whose USB product string is the one of that firmware.
    fn detect_cjtag(&mut self, usb_product: &str) -> Result<(), CmsisDapError> {
        self.cjtag_implemented = tools::is_cherrydap(usb_product)
            && commands::send_command(&mut self.device, &CherryDapCjtagCommand {})?;
        Ok(())
    }

    /// Set maximum JTAG/SWD clock frequency to use, in Hz.
    ///
    /// The actual clock frequency used by the device might be lower.
    fn set_swj_clock(&mut self, clock_speed_hz: u32) -> Result<(), CmsisDapError> {
        let request = SWJClockRequest { clock_speed_hz };
        commands::send_command(&mut self.device, &request).and_then(|v| match v.status {
            Status::DapOk => Ok(()),
            Status::DapError => Err(CmsisDapError::ErrorResponse(RequestError::SWJClock {
                request,
            })),
        })
    }

    fn transfer_configure(&mut self, request: ConfigureRequest) -> Result<(), CmsisDapError> {
        self.transfer_wait_retry = request.wait_retry;
        commands::send_command(&mut self.device, &request).and_then(|v| match v.status {
            Status::DapOk => Ok(()),
            Status::DapError => Err(CmsisDapError::ErrorResponse(
                RequestError::TransferConfigure { request },
            )),
        })
    }

    fn configure_swd(
        &mut self,
        request: swd::configure::ConfigureRequest,
    ) -> Result<(), CmsisDapError> {
        commands::send_command(&mut self.device, &request).and_then(|v| match v.status {
            Status::DapOk => Ok(()),
            Status::DapError => Err(CmsisDapError::ErrorResponse(RequestError::SwdConfigure {
                request,
            })),
        })
    }

    /// Reset JTAG state machine to Test-Logic-Reset.
    fn jtag_ensure_test_logic_reset(&mut self) -> Result<(), CmsisDapError> {
        let sequence = JtagSequence::no_capture(true, bits![0; 6])?;
        let sequences = vec![sequence];

        self.send_jtag_sequences(JtagSequenceRequest::new(sequences)?)?;

        Ok(())
    }

    /// Reset JTAG state machine to Run-Test/Idle, as requisite precondition for DAP_Transfer commands.
    fn jtag_ensure_run_test_idle(&mut self) -> Result<(), CmsisDapError> {
        // These could be coalesced into one sequence request, but for now we'll keep things simple.

        // First reach Test-Logic-Reset
        self.jtag_ensure_test_logic_reset()?;

        // Then transition to Run-Test-Idle
        let sequence = JtagSequence::no_capture(false, bits![0; 1])?;
        let sequences = vec![sequence];
        self.send_jtag_sequences(JtagSequenceRequest::new(sequences)?)?;

        Ok(())
    }

    /// Scan JTAG chain, detecting TAPs and their IDCODEs and IR lengths.
    ///
    /// If IR lengths for each TAP are known, provide them in `ir_lengths`.
    ///
    /// Returns a new JTAG chain.
    fn jtag_scan(
        &mut self,
        ir_lengths: Option<&[usize]>,
    ) -> Result<Vec<ScanChainElement>, CmsisDapError> {
        let (ir, dr) = self.jtag_reset_scan()?;
        let idcodes = extract_idcodes(&dr)?;
        let ir_lens = extract_ir_lengths(&ir, idcodes.len(), ir_lengths)?;

        Ok(idcodes
            .into_iter()
            .zip(ir_lens)
            .map(|(idcode, irlen)| ScanChainElement {
                ir_len: Some(irlen as u8),
                name: idcode.map(|i| i.to_string()),
            })
            .collect())
    }

    /// Capture the power-up scan chain values, including all IDCODEs.
    ///
    /// Returns the IR and DR results as (IR, DR).
    fn jtag_reset_scan(&mut self) -> Result<(BitVec, BitVec), CmsisDapError> {
        let dr = self.jtag_scan_dr()?;
        let ir = self.jtag_scan_ir()?;

        // Return to Run-Test/Idle, so the probe is ready for DAP_Transfer commands again.
        self.jtag_ensure_run_test_idle()?;

        Ok((ir, dr))
    }

    /// Detect the IR chain length and return its current contents.
    ///
    /// Replaces the current contents with all 1s (BYPASS) and enters
    /// the Run-Test/Idle state.
    fn jtag_scan_ir(&mut self) -> Result<BitVec, CmsisDapError> {
        self.jtag_ensure_shift_ir()?;
        let data = self.jtag_scan_inner("IR")?;
        Ok(data)
    }

    /// Detect the DR chain length and return its contents.
    ///
    /// Replaces the current contents with all 1s and enters
    /// the Run-Test/Idle state.
    fn jtag_scan_dr(&mut self) -> Result<BitVec, CmsisDapError> {
        self.jtag_ensure_shift_dr()?;
        let data = self.jtag_scan_inner("DR")?;
        Ok(data)
    }

    /// Detect current chain length and return its contents.
    /// Must already be in either Shift-IR or Shift-DR state.
    fn jtag_scan_inner(&mut self, name: &'static str) -> Result<BitVec, CmsisDapError> {
        // Max scan chain length (in bits) to attempt to detect.
        const MAX_LENGTH: usize = 128;
        // How many bytes to write out / read in per request.
        const BYTES_PER_REQUEST: usize = 16;
        // How many requests are needed to read/write at least MAX_LENGTH bits.
        const REQUESTS: usize = MAX_LENGTH.div_ceil(BYTES_PER_REQUEST * 8);

        // Completely fill xR with 0s, capture result.
        let mut tdo_bytes: BitVec = BitVec::with_capacity(REQUESTS * BYTES_PER_REQUEST * 8);
        for _ in 0..REQUESTS {
            let sequences = vec![
                JtagSequence::capture(false, bits![0; 64])?,
                JtagSequence::capture(false, bits![0; 64])?,
            ];

            tdo_bytes.extend_from_bitslice(
                &self.send_jtag_sequences(JtagSequenceRequest::new(sequences)?)?,
            );
        }
        let d0 = tdo_bytes;

        // Completely fill xR with 1s, capture result.
        let mut tdo_bytes: BitVec<u8> = BitVec::with_capacity(REQUESTS * BYTES_PER_REQUEST * 8);
        for _ in 0..REQUESTS {
            let sequences = vec![
                JtagSequence::capture(false, bits![1; 64])?,
                JtagSequence::capture(false, bits![1; 64])?,
            ];

            tdo_bytes.extend_from_bitslice(
                &self.send_jtag_sequences(JtagSequenceRequest::new(sequences)?)?,
            );
        }
        let d1 = tdo_bytes;

        // Find first 1 in d1, which indicates length of register.
        let n = match d1.first_one() {
            Some(n) => {
                tracing::info!("JTAG {name} scan chain detected as {n} bits long");
                n
            }
            None => {
                let expected_bit = 1;
                tracing::error!(
                    "JTAG {name} scan chain either broken or too long: did not detect {expected_bit}"
                );
                return Err(CmsisDapError::ErrorResponse(
                    RequestError::BrokenScanChain { name, expected_bit },
                ));
            }
        };

        // Check at least one register is detected in the scan chain.
        if n == 0 {
            tracing::error!("JTAG {name} scan chain is empty");
            return Err(CmsisDapError::ErrorResponse(RequestError::EmptyScanChain {
                name,
            }));
        }

        // Check d0[n..] are all 0.
        if d0[n..].any() {
            let expected_bit = 0;
            tracing::error!(
                "JTAG {name} scan chain either broken or too long: did not detect {expected_bit}"
            );
            return Err(CmsisDapError::ErrorResponse(
                RequestError::BrokenScanChain { name, expected_bit },
            ));
        }

        // Extract d0[..n] as the initial scan chain contents.
        let data = d0[..n].to_bitvec();

        Ok(data)
    }

    fn jtag_ensure_shift_dr(&mut self) -> Result<(), CmsisDapError> {
        // Transition to Test-Logic-Reset.
        self.jtag_ensure_test_logic_reset()?;

        // Transition to Shift-DR
        let sequences = vec![
            JtagSequence::no_capture(false, bits![0; 1])?,
            JtagSequence::no_capture(true, bits![0; 1])?,
            JtagSequence::no_capture(false, bits![0; 2])?,
        ];
        self.send_jtag_sequences(JtagSequenceRequest::new(sequences)?)?;

        Ok(())
    }

    fn jtag_ensure_shift_ir(&mut self) -> Result<(), CmsisDapError> {
        // Transition to Test-Logic-Reset.
        self.jtag_ensure_test_logic_reset()?;

        // Transition to Shift-IR
        let sequences = vec![
            JtagSequence::no_capture(false, bits![0; 1])?,
            JtagSequence::no_capture(true, bits![0; 2])?,
            JtagSequence::no_capture(false, bits![0; 2])?,
        ];
        self.send_jtag_sequences(JtagSequenceRequest::new(sequences)?)?;

        Ok(())
    }

    fn send_jtag_configure(&mut self, request: JtagConfigureRequest) -> Result<(), CmsisDapError> {
        commands::send_command(&mut self.device, &request).and_then(|v| match v.status {
            Status::DapOk => Ok(()),
            Status::DapError => Err(CmsisDapError::ErrorResponse(RequestError::JtagConfigure {
                request,
            })),
        })
    }

    fn send_jtag_sequences(
        &mut self,
        request: JtagSequenceRequest,
    ) -> Result<BitVec, CmsisDapError> {
        commands::send_command(&mut self.device, &request).and_then(|v| match v {
            JtagSequenceResponse(Status::DapOk, tdo) => Ok(tdo),
            JtagSequenceResponse(Status::DapError, _) => {
                Err(CmsisDapError::ErrorResponse(RequestError::JtagSequence {
                    request,
                }))
            }
        })
    }

    fn send_swj_sequences(&mut self, request: SequenceRequest) -> Result<(), CmsisDapError> {
        // Ensure all pending commands are processed.
        //self.process_batch()?;

        commands::send_command(&mut self.device, &request).and_then(|v| match v {
            SequenceResponse(Status::DapOk) => Ok(()),
            SequenceResponse(Status::DapError) => {
                Err(CmsisDapError::ErrorResponse(RequestError::SwjSequence {
                    request,
                }))
            }
        })
    }

    /// Read the CTRL register from the currently selected debug port.
    ///
    /// According to the ARM specification, this *should* never fail.
    /// In practice, it can unfortunately happen.
    ///
    /// To avoid an endless recursion in this cases, this function is provided
    /// as an alternative to [`Self::process_batch()`]. This function will return any errors,
    /// and not retry any transfers.
    fn read_ctrl_register(&mut self) -> Result<Ctrl, ArmError> {
        let mut request = TransferRequest::read(Ctrl::ADDRESS);
        request.dap_index = self.jtag_state.chain_params.index as u8;
        let response =
            commands::send_command(&mut self.device, &request).map_err(DebugProbeError::from)?;

        // We can assume that the single transfer is always executed,
        // no need to check here.

        if response.last_transfer_response.protocol_error {
            // TODO: What does this protocol error mean exactly?
            //       Should be verified in CMSIS-DAP spec
            Err(DapError::Protocol(
                self.protocol
                    .expect("A wire protocol should have been selected by now"),
            )
            .into())
        } else {
            if response.last_transfer_response.ack != Ack::Ok {
                tracing::debug!(
                    "Error reading debug port CTRL register: {:?}. This should never fail!",
                    response.last_transfer_response.ack
                );
            }

            match response.last_transfer_response.ack {
                Ack::Ok => {
                    Ok(Ctrl(response.transfers[0].data.expect(
                        "CMSIS-DAP probe should always return data for a read.",
                    )))
                }
                Ack::Wait => Err(DapError::WaitResponse.into()),
                Ack::Fault => Err(DapError::FaultResponse.into()),
                Ack::NoAck => Err(DapError::NoAcknowledge.into()),
            }
        }
    }

    fn write_abort(&mut self, abort: Abort) -> Result<(), ArmError> {
        if self.protocol.is_some_and(WireProtocol::is_jtag) {
            // A JTAG-DP has only DAPABORT, and clears its sticky flags through CTRL/STAT. The
            // abort goes first, because CTRL/STAT answers WAIT while an AP transaction is stuck.
            let value = u32::from(abort);
            if value & 1 != 0 {
                let request = WriteAbortRequest {
                    dap_index: self.jtag_state.chain_params.index as u8,
                    value: 1,
                };
                let response = commands::send_command(&mut self.device, &request)
                    .map_err(DebugProbeError::from)?;
                if response.status == Status::DapError {
                    return Err(DebugProbeError::from(CmsisDapError::ErrorResponse(
                        RequestError::WriteAbort { request },
                    ))
                    .into());
                }
            }
            if value & !1 != 0 {
                self.clear_jtag_sticky_err()?;
            }
            return Ok(());
        }

        self.write_dp_register(Abort::ADDRESS, abort.into())
    }

    fn write_dp_register(
        &mut self,
        address: DpRegisterAddress,
        value: u32,
    ) -> Result<(), ArmError> {
        let mut request = TransferRequest::write(address, value);
        request.dap_index = self.jtag_state.chain_params.index as u8;
        let response =
            commands::send_command(&mut self.device, &request).map_err(DebugProbeError::from)?;

        // We can assume that the single transfer is always executed,
        // no need to check here.

        if response.last_transfer_response.protocol_error {
            // TODO: What does this protocol error mean exactly?
            //       Should be verified in CMSIS-DAP spec
            Err(DapError::Protocol(
                self.protocol
                    .expect("A wire protocol should have been selected by now"),
            )
            .into())
        } else {
            match response.last_transfer_response.ack {
                Ack::Ok => Ok(()),
                Ack::Wait => Err(DapError::WaitResponse.into()),
                Ack::Fault => Err(DapError::FaultResponse.into()),
                Ack::NoAck => Err(DapError::NoAcknowledge.into()),
            }
        }
    }

    // Reads the CTRL/STAT register, and clears the sticky error flag if is set (or if the read
    // faults, which shouldn't happen, but is observed to happen on some PSOC devices).
    fn handle_sticky_err(&mut self) -> Result<(), ArmError> {
        let ctrl = self.read_ctrl_register();
        tracing::trace!("Ctrl/Stat register value is: {:?}", ctrl);

        match ctrl {
            Ok(ctrl) if !ctrl.sticky_err() => Ok(()),
            Ok(_) | Err(ArmError::Dap(DapError::FaultResponse)) => {
                // Clear sticky error flags.
                self.write_abort({
                    let mut abort = Abort(0);
                    abort.set_stkerrclr(true);
                    abort
                })
            }
            Err(e) => Err(e),
        }
    }

    /// Set SWO port to use requested transport.
    ///
    /// Check the probe capabilities to determine which transports are available.
    fn set_swo_transport(
        &mut self,
        transport: swo::TransportRequest,
    ) -> Result<(), DebugProbeError> {
        let response = commands::send_command(&mut self.device, &transport)?;
        match response.status {
            Status::DapOk => Ok(()),
            Status::DapError => {
                Err(CmsisDapError::ErrorResponse(RequestError::SwoTransport { transport }).into())
            }
        }
    }

    /// Set SWO port to specified mode.
    ///
    /// Check the probe capabilities to determine which modes are available.
    fn set_swo_mode(&mut self, mode: swo::ModeRequest) -> Result<(), DebugProbeError> {
        let response = commands::send_command(&mut self.device, &mode)?;
        match response.status {
            Status::DapOk => Ok(()),
            Status::DapError => {
                Err(CmsisDapError::ErrorResponse(RequestError::SwoMode { mode }).into())
            }
        }
    }

    /// Set SWO port to specified baud rate.
    ///
    /// Returns `SwoBaudrateNotConfigured` if the probe returns 0,
    /// indicating the requested baud rate was not configured,
    /// and returns the configured baud rate on success (which
    /// may differ from the requested baud rate).
    fn set_swo_baudrate(&mut self, request: swo::BaudrateRequest) -> Result<u32, DebugProbeError> {
        let response = commands::send_command(&mut self.device, &request)?;
        tracing::debug!("Requested baud {}, got {}", request.baudrate, response);
        if response == 0 {
            Err(CmsisDapError::SwoBaudrateNotConfigured.into())
        } else {
            Ok(response)
        }
    }

    /// Start SWO trace data capture.
    fn start_swo_capture(&mut self) -> Result<(), DebugProbeError> {
        let command = swo::ControlRequest::Start;
        let response = commands::send_command(&mut self.device, &command)?;
        match response.status {
            Status::DapOk => Ok(()),
            Status::DapError => {
                Err(CmsisDapError::ErrorResponse(RequestError::SwoControl { command }).into())
            }
        }
    }

    /// Stop SWO trace data capture.
    fn stop_swo_capture(&mut self) -> Result<(), DebugProbeError> {
        let command = swo::ControlRequest::Stop;
        let response = commands::send_command(&mut self.device, &command)?;
        match response.status {
            Status::DapOk => Ok(()),
            Status::DapError => {
                Err(CmsisDapError::ErrorResponse(RequestError::SwoControl { command }).into())
            }
        }
    }

    /// Fetch current SWO trace status.
    #[expect(dead_code)]
    fn get_swo_status(&mut self) -> Result<swo::StatusResponse, DebugProbeError> {
        Ok(commands::send_command(
            &mut self.device,
            &swo::StatusRequest,
        )?)
    }

    /// Fetch extended SWO trace status.
    ///
    /// request.request_status: request trace status
    /// request.request_count: request remaining bytes in trace buffer
    /// request.request_index: request sequence number and timestamp of next trace sequence
    #[expect(dead_code)]
    fn get_swo_extended_status(
        &mut self,
        request: swo::ExtendedStatusRequest,
    ) -> Result<swo::ExtendedStatusResponse, DebugProbeError> {
        Ok(commands::send_command(&mut self.device, &request)?)
    }

    /// Fetch latest SWO trace data by sending a DAP_SWO_Data request.
    fn get_swo_data(&mut self) -> Result<Vec<u8>, DebugProbeError> {
        match self.swo_buffer_size {
            Some(swo_buffer_size) => {
                // We'll request the smaller of the probe's SWO buffer and
                // its maximum packet size. If the probe has less data to
                // send it will respond with as much as it can.
                let n = usize::min(swo_buffer_size, self.packet_size as usize) as u16;

                let response: swo::DataResponse =
                    commands::send_command(&mut self.device, &swo::DataRequest { max_count: n })?;
                if response.status.error {
                    Err(CmsisDapError::SwoTraceStreamError.into())
                } else {
                    Ok(response.data)
                }
            }
            None => Ok(Vec::new()),
        }
    }

    fn connect_if_needed(&mut self) -> Result<(), DebugProbeError> {
        if self.connected {
            return Ok(());
        }

        let protocol: ConnectRequest = match self.protocol {
            Some(WireProtocol::CJtag(_)) => ConnectRequest::CJtag,
            Some(WireProtocol::Jtag) => ConnectRequest::Jtag,
            Some(WireProtocol::Swd) => ConnectRequest::Swd,
            None => ConnectRequest::DefaultPort,
        };

        let used_protocol =
            commands::send_command(&mut self.device, &protocol).and_then(|v| match v {
                ConnectResponse::SuccessfulInitForSWD => Ok(WireProtocol::Swd),
                ConnectResponse::SuccessfulInitForJTAG => Ok(WireProtocol::Jtag),
                ConnectResponse::SuccessfulInitForCJTAG => {
                    Ok(WireProtocol::CJtag(CjtagActivation::Long))
                }
                ConnectResponse::InitFailed => {
                    let error = match self.protocol {
                        None => RequestError::DefaultProtocolFailed,
                        protocol => RequestError::InitFailed { protocol },
                    };
                    Err(CmsisDapError::ErrorResponse(error))
                }
            })?;

        // Store the actually used protocol, to handle cases where the default protocol is used.
        tracing::info!("Using protocol {}", used_protocol);
        self.protocol = Some(used_protocol);

        // If operating under JTAG, try to bring the JTAG machinery out of reset. Ignore errors
        // since not all probes support this.
        if matches!(self.protocol, Some(WireProtocol::Jtag)) {
            commands::send_command(
                &mut self.device,
                &SWJPinsRequestBuilder::new().ntrst(true).build(),
            )
            .ok();
        }
        self.connected = true;
        self.jtag_configured = false;

        Ok(())
    }

    pub(crate) fn configure_jtag(&mut self, skip_scan: bool) -> Result<(), DebugProbeError> {
        // Until the new chain is in the probe, the old one may not describe the target.
        self.jtag_configured = false;

        let ir_lengths = if skip_scan {
            let expected = self
                .jtag_state
                .expected_scan_chain
                .clone()
                .unwrap_or_default();

            self.jtag_state.scan_chain = expected.clone();
            self.jtag_state.idcodes.clear();
            let selected = self.jtag_state.chain_params.index;
            if let Some(params) = crate::probe::jtag::ChainParams::from_jtag_chain(
                &self.jtag_state.scan_chain,
                selected,
            ) {
                tracing::debug!("Re-measured chain params after reconfigure: {params:?}");
                self.jtag_state.chain_params = params;
            }

            expected
                .iter()
                .filter_map(|s| s.ir_len)
                .collect::<Vec<u8>>()
        } else {
            let chain = self.jtag_scan(
                self.jtag_state
                    .expected_scan_chain
                    .as_ref()
                    .map(|chain| {
                        chain
                            .iter()
                            .filter_map(|s| s.ir_len)
                            .map(|s| s as usize)
                            .collect::<Vec<usize>>()
                    })
                    .as_deref(),
            )?;
            chain.iter().map(|item| item.ir_len()).collect()
        };
        tracing::info!("Configuring JTAG with ir lengths: {:?}", ir_lengths);
        self.send_jtag_configure(JtagConfigureRequest::new(ir_lengths)?)?;
        self.jtag_configured = true;

        Ok(())
    }

    /// The packet size the probe reported, in bytes.
    pub fn packet_size(&self) -> usize {
        usize::from(self.packet_size)
    }

    /// The number of packets the probe buffers, as it reported when it was opened.
    pub fn packet_count(&self) -> u8 {
        self.packet_count
    }

    /// What the probe implements, as it reported when it was opened.
    pub fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    /// Asks the probe for the strings it reports through `DAP_Info`.
    pub fn dap_info(&mut self) -> Result<DapInfo, DebugProbeError> {
        let device = &mut self.device;
        Ok(DapInfo {
            vendor: commands::send_command(device, &VendorCommand {})?,
            product: commands::send_command(device, &ProductIdCommand {})?,
            serial_number: commands::send_command(device, &SerialNumberCommand {})?,
            protocol_version: commands::send_command(device, &FirmwareVersionCommand {})?,
            target_device_vendor: commands::send_command(device, &TargetDeviceVendorCommand {})?,
            target_device_name: commands::send_command(device, &TargetDeviceNameCommand {})?,
            target_board_vendor: commands::send_command(device, &TargetBoardVendorCommand {})?,
            target_board_name: commands::send_command(device, &TargetBoardNameCommand {})?,
            product_firmware_version: commands::send_command(
                device,
                &ProductFirmwareVersionCommand {},
            )?,
        })
    }

    /// Send a vendor command and return its response payload.
    ///
    /// The command ID and payload are defined by the probe firmware. The response excludes the
    /// command ID and may include packet padding.
    ///
    /// The payload must fit in one packet, leaving one byte for the command ID: at most
    /// [`packet_size`](Self::packet_size) - 1 bytes. Callers must interpret the response using
    /// the vendor's protocol, including any status bytes. A probe that rejects the command with
    /// `ID_DAP_Invalid` returns [`DebugProbeError::CommandNotSupportedByProbe`].
    pub fn send_vendor_command(
        &mut self,
        command_id: VendorCommandId,
        payload: &[u8],
    ) -> Result<Vec<u8>, DebugProbeError> {
        commands::send_command(
            &mut self.device,
            &commands::VendorCommandRequest {
                command_id,
                payload,
            },
        )
        .map_err(|error| match error {
            // Firmware answers a command ID it has no handler for with `ID_DAP_Invalid` alone.
            CmsisDapError::Send {
                source: SendError::CommandIdMismatch(0xFF, _),
                ..
            } => DebugProbeError::CommandNotSupportedByProbe {
                command_name: "vendor command",
            },
            error => error.into(),
        })
    }
}

/// The strings a CMSIS-DAP probe reports through `DAP_Info`. One the probe does not report is
/// `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DapInfo {
    /// The vendor name (`DAP_Info` 0x01).
    pub vendor: Option<String>,
    /// The product name (0x02).
    pub product: Option<String>,
    /// The serial number (0x03).
    pub serial_number: Option<String>,
    /// The CMSIS-DAP protocol version (0x04), such as `2.1.0`.
    pub protocol_version: Option<String>,
    /// The vendor of the target device, on a probe built into its board (0x05).
    pub target_device_vendor: Option<String>,
    /// The name of the target device, on a probe built into its board (0x06).
    pub target_device_name: Option<String>,
    /// The vendor of the board the probe is built into (0x07).
    pub target_board_vendor: Option<String>,
    /// The name of the board the probe is built into (0x08).
    pub target_board_name: Option<String>,
    /// The version of the probe's firmware (0x09), from CMSIS-DAP 2.1.
    pub product_firmware_version: Option<String>,
}

impl DebugProbe for CmsisDap {
    fn get_name(&self) -> &str {
        match &self.device {
            CmsisDapDevice::V2 { handle, .. } => format!(
                "CMSIS-DAP V2 IF: {} DESC: {:?}",
                handle.interface_number(),
                handle.descriptor()
            )
            .leak(),

            CmsisDapDevice::Tcp { device, .. } => {
                format!("CMSIS-DAP TCP {}", device.address()).leak()
            }

            #[cfg(test)]
            CmsisDapDevice::Fake(_) => "CMSIS-DAP fake",

            #[cfg(feature = "cmsisdap_v1")]
            _ => "CMSIS-DAP V1",
        }
    }

    /// Get the currently set maximum speed.
    ///
    /// CMSIS-DAP offers no possibility to get the actual speed used.
    fn speed_khz(&self) -> u32 {
        self.speed_khz
    }

    /// For CMSIS-DAP, we can set the maximum speed. The actual speed
    /// used by the probe cannot be determined, but it will not be
    /// higher than this value.
    fn set_speed(&mut self, speed_khz: u32) -> Result<u32, DebugProbeError> {
        self.set_swj_clock(speed_khz * 1_000)?;
        self.speed_khz = speed_khz;

        Ok(speed_khz)
    }

    /// Enters debug mode.
    #[tracing::instrument(skip(self))]
    fn attach(&mut self) -> Result<(), DebugProbeError> {
        tracing::debug!("Attaching to target system (clock = {}kHz)", self.speed_khz);

        // Run connect sequence (may already be done earlier via swj operations)
        self.connect_if_needed()?;

        // Set speed after connecting as it can be reset during protocol selection
        self.set_speed(self.speed_khz)?;

        self.transfer_configure(ConfigureRequest {
            idle_cycles: 0,
            wait_retry: 0xffff,
            match_retry: 0,
        })?;

        if self.active_protocol().is_some_and(WireProtocol::is_jtag) {
            // no-op: we configure JTAG in debug_port_setup,
            // because that is where we execute the SWJ-DP Switch Sequence
            // to ensure the debug port is ready for JTAG signals,
            // at which point we can interrogate the scan chain
            // and configure the probe with the given IR lengths.
        } else {
            self.configure_swd(swd::configure::ConfigureRequest {})?;
        }

        // Tell the probe we are connected so it can turn on an LED.
        let _: Result<HostStatusResponse, _> =
            commands::send_command(&mut self.device, &HostStatusRequest::connected(true));

        Ok(())
    }

    /// Leave debug mode.
    fn detach(&mut self) -> Result<(), crate::Error> {
        if self.swo_active {
            self.disable_swo()?;
        }

        let response = commands::send_command(&mut self.device, &DisconnectRequest {})
            .map_err(DebugProbeError::from)?;

        // Tell probe we are disconnected so it can turn off its LED.
        let request = HostStatusRequest::connected(false);
        let _: Result<HostStatusResponse, _> = commands::send_command(&mut self.device, &request);

        self.connected = false;
        self.jtag_configured = false;

        match response {
            DisconnectResponse(Status::DapOk) => Ok(()),
            DisconnectResponse(Status::DapError) => Err(crate::Error::Probe(
                CmsisDapError::ErrorResponse(RequestError::HostStatus { request }).into(),
            )),
        }
    }

    fn select_protocol(&mut self, protocol: WireProtocol) -> Result<(), DebugProbeError> {
        self.jtag_configured = false;
        match protocol {
            WireProtocol::Jtag if self.capabilities.jtag_implemented => {
                self.protocol = Some(WireProtocol::Jtag);
                Ok(())
            }
            // The probe activates the target when it connects, with the one sequence that its
            // firmware has, and translates the JTAG commands to OScan1 from then on.
            WireProtocol::CJtag(CjtagActivation::Long) if self.cjtag_implemented => {
                self.protocol = Some(protocol);
                Ok(())
            }
            WireProtocol::Swd if self.capabilities.swd_implemented => {
                self.protocol = Some(WireProtocol::Swd);
                Ok(())
            }
            _ => Err(DebugProbeError::UnsupportedProtocol(protocol)),
        }
    }

    fn active_protocol(&self) -> Option<WireProtocol> {
        self.protocol
    }

    /// Asserts the nRESET pin.
    fn target_reset(&mut self) -> Result<(), DebugProbeError> {
        self.reset_line.check_assert()?;
        commands::send_command(&mut self.device, &ResetRequest).map(|v: ResetResponse| {
            tracing::info!("Target reset response: {:?}", v);
        })?;
        Ok(())
    }

    fn target_reset_assert(&mut self) -> Result<(), DebugProbeError> {
        self.reset_line.check_assert()?;
        let request = SWJPinsRequestBuilder::new().nreset(false).build();

        commands::send_command(&mut self.device, &request).map(|v: SWJPinsResponse| {
            tracing::info!("Pin response: {:?}", v);
        })?;
        Ok(())
    }

    fn target_reset_deassert(&mut self) -> Result<(), DebugProbeError> {
        let request = SWJPinsRequestBuilder::new().nreset(true).build();

        commands::send_command(&mut self.device, &request).map(|v: SWJPinsResponse| {
            tracing::info!("Pin response: {:?}", v);
        })?;
        Ok(())
    }

    fn set_reset_line_connected(&mut self, connected: bool) {
        self.reset_line.set_connected(connected);
    }

    fn get_swo_interface(&self) -> Option<&dyn SwoAccess> {
        Some(self as _)
    }

    fn get_swo_interface_mut(&mut self) -> Option<&mut dyn SwoAccess> {
        Some(self as _)
    }

    fn try_get_arm_debug_interface<'probe>(
        self: Box<Self>,
        sequence: Arc<dyn ArmDebugSequence>,
    ) -> Result<Box<dyn ArmDebugInterface + 'probe>, (Box<dyn DebugProbe>, ArmError)> {
        Ok(ArmCommunicationInterface::create(
            Box::new(CmsisDapTransport(self)),
            sequence,
            false,
        ))
    }

    fn has_arm_interface(&self) -> bool {
        true
    }

    fn into_probe(self: Box<Self>) -> Box<dyn DebugProbe> {
        self
    }

    fn try_as_jtag_chain(&mut self) -> Option<JtagChain<'_>> {
        Some(JtagChain::new(self))
    }

    fn try_as_swd_probe_mut(&mut self) -> Option<&mut dyn SwdProbe> {
        Some(self)
    }

    fn try_as_jtag_chain_access_mut(&mut self) -> Option<&mut dyn JtagChainAccess> {
        Some(self)
    }

    fn try_as_swd_probe(self: Box<Self>) -> Result<Box<dyn SwdProbe>, Box<dyn DebugProbe>> {
        match self.protocol {
            Some(protocol) if protocol.is_jtag() => Err(self.into_probe()),
            _ => Ok(self),
        }
    }

    fn has_riscv_interface(&self) -> bool {
        // This probe is intended for RISC-V.
        true
    }

    fn try_get_riscv_interface_builder<'probe>(
        &'probe mut self,
    ) -> Result<Box<dyn RiscvInterfaceBuilder<'probe> + 'probe>, RiscvError> {
        Ok(Box::new(JtagDtmBuilder::new(self)))
    }

    fn try_get_xtensa_interface<'probe>(
        &'probe mut self,
        state: &'probe mut XtensaDebugInterfaceState,
    ) -> Result<XtensaCommunicationInterface<'probe>, XtensaError> {
        Ok(XtensaCommunicationInterface::new(self, state))
    }

    fn has_xtensa_interface(&self) -> bool {
        true
    }

    fn core_status_notification(&mut self, status: CoreStatus) -> Result<(), DebugProbeError> {
        let running = status.is_running();
        commands::send_command(&mut self.device, &HostStatusRequest::running(running))?;
        Ok(())
    }
}

impl SwoAccess for CmsisDap {
    fn enable_swo(&mut self, config: &SwoConfig) -> Result<(), ArmError> {
        let caps = self.capabilities;

        // Check requested mode is available in probe capabilities
        match config.mode() {
            SwoMode::Uart if !caps.swo_uart_implemented => {
                return Err(ArmError::Probe(CmsisDapError::SwoModeNotAvailable.into()));
            }
            SwoMode::Manchester if !caps.swo_manchester_implemented => {
                return Err(ArmError::Probe(CmsisDapError::SwoModeNotAvailable.into()));
            }
            _ => (),
        }

        // Stop any ongoing trace
        self.stop_swo_capture()?;

        // Set transport. If the dedicated endpoint is available and we have opened
        // the probe in V2 mode and it has an SWO endpoint, request that, otherwise
        // request the DAP_SWO_Data polling mode.
        if caps.swo_streaming_trace_implemented && self.device.swo_streaming_supported() {
            tracing::debug!("Starting SWO capture with streaming transport");
            self.set_swo_transport(swo::TransportRequest::WinUsbEndpoint)?;
            self.swo_streaming = true;
        } else {
            tracing::debug!("Starting SWO capture with polled transport");
            self.set_swo_transport(swo::TransportRequest::DataCommand)?;
            self.swo_streaming = false;
        }

        // Set mode. We've already checked that the requested mode is listed as supported.
        match config.mode() {
            SwoMode::Uart => self.set_swo_mode(swo::ModeRequest::Uart)?,
            SwoMode::Manchester => self.set_swo_mode(swo::ModeRequest::Manchester)?,
        }

        // Set baud rate.
        let baud = self.set_swo_baudrate(swo::BaudrateRequest {
            baudrate: config.baud(),
        })?;
        if baud != config.baud() {
            tracing::warn!(
                "Target SWO baud rate not met: requested {}, got {}",
                config.baud(),
                baud
            );
        }

        self.start_swo_capture()?;

        self.swo_active = true;
        Ok(())
    }

    fn disable_swo(&mut self) -> Result<(), ArmError> {
        tracing::debug!("Stopping SWO capture");
        self.stop_swo_capture()?;
        self.swo_active = false;
        Ok(())
    }

    fn read_swo_timeout(&mut self, timeout: Duration) -> Result<Vec<u8>, ArmError> {
        if self.swo_active {
            if self.swo_streaming {
                let buffer = self
                    .device
                    .read_swo_stream(timeout)
                    .map_err(DebugProbeError::from)?;
                tracing::trace!("SWO streaming buffer: {:?}", buffer);
                Ok(buffer)
            } else {
                let data = self.get_swo_data()?;
                tracing::trace!("SWO polled data: {:?}", data);
                Ok(data)
            }
        } else {
            Ok(Vec::new())
        }
    }

    fn swo_poll_interval_hint(&mut self, config: &SwoConfig) -> Option<Duration> {
        let caps = self.capabilities;
        if caps.swo_streaming_trace_implemented && self.device.swo_streaming_supported() {
            // Streaming reads block waiting for new data so any polling interval is fine
            Some(Duration::from_secs(0))
        } else {
            match self.swo_buffer_size {
                // Given the buffer size and SWO baud rate we can estimate a poll rate.
                Some(buf_size) => poll_interval_from_buf_size(config, buf_size),

                // If we don't know the buffer size, we can't give a meaningful hint.
                None => None,
            }
        }
    }

    fn swo_buffer_size(&mut self) -> Option<usize> {
        self.swo_buffer_size
    }
}

impl Drop for CmsisDap {
    fn drop(&mut self) {
        tracing::debug!("Detaching from CMSIS-DAP probe");
        if self.swo_active {
            let _ = self.disable_swo();
        }

        let _ = self.detach();
    }
}

impl From<ScanChainError> for CmsisDapError {
    fn from(error: ScanChainError) -> Self {
        match error {
            ScanChainError::InvalidIdCode => CmsisDapError::InvalidIdCode,
            ScanChainError::InvalidIR => CmsisDapError::InvalidIR,
        }
    }
}

#[cfg(test)]
mod tcp_address_tests {
    use super::{DebugProbeSelector, tcp_address};

    fn address(selector: &str) -> Option<String> {
        tcp_address(&selector.parse::<DebugProbeSelector>().unwrap()).map(str::to_string)
    }

    #[test]
    fn both_forms_name_the_same_address() {
        let address_of = address("tcp://cmsis-dap@192.168.1.50:4441");
        assert_eq!(address_of.as_deref(), Some("192.168.1.50:4441"));
        assert_eq!(address("0000:0001:192.168.1.50:4441"), address_of);
        assert_eq!(address("tcp://xvc@192.168.1.50:2542"), None);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use super::commands::{
        self, CmsisDapDevice, CmsisDapError, CommandId, DEFAULT_USB_TIMEOUT, SendError,
        fake::{FakeProbe, Reply, standard_reply},
        ignore_unknown_command,
    };
    use super::commands::{Request, general::info::PacketSizeCommand};
    use super::{
        CapabilitiesCommand, CmsisDap, DapInfo, HostStatusResponse, PacketCountCommand,
        VendorCommandId,
    };
    use crate::probe::{CjtagActivation, DebugProbe, DebugProbeError, WireProtocol};

    const VENDOR_COMMAND: VendorCommandId = VendorCommandId::new(0x8F).unwrap();

    fn failed(source: SendError) -> Result<HostStatusResponse, CmsisDapError> {
        Err(CmsisDapError::Send {
            command_id: CommandId::HostStatus,
            source,
        })
    }

    #[test]
    fn only_an_unknown_command_reply_is_ignored() {
        assert!(ignore_unknown_command(Ok(HostStatusResponse)).is_ok());
        assert!(
            ignore_unknown_command(failed(SendError::CommandIdMismatch(
                0xFF,
                CommandId::HostStatus
            )))
            .is_ok()
        );
        assert!(
            ignore_unknown_command(failed(SendError::CommandIdMismatch(0xFF, CommandId::Info)))
                .is_ok()
        );
        assert!(
            ignore_unknown_command(failed(SendError::CommandIdMismatch(
                0x00,
                CommandId::HostStatus
            )))
            .is_err()
        );
        assert!(ignore_unknown_command(failed(SendError::Timeout)).is_err());
    }

    #[test]
    fn vendor_command_sends_opaque_payload_and_returns_reply_bytes() {
        let probe = FakeProbe::shared(64, |command| match command {
            [0x8F, 0x12, 0x34, ..] => Reply::Now(vec![0x8F, 0xA5, 0, 0]),
            command => standard_reply(command, 64, 4),
        });
        let mut dap = CmsisDap::new_from_device(CmsisDapDevice::Fake(probe.clone())).unwrap();

        let response = dap
            .send_vendor_command(VENDOR_COMMAND, &[0x12, 0x34])
            .unwrap();

        assert_eq!(response, [0xA5, 0, 0]);
        assert_eq!(
            probe.lock().unwrap().sent.last().unwrap(),
            &[0x8F, 0x12, 0x34]
        );
    }

    #[test]
    fn a_vendor_payload_fills_at_most_one_packet() {
        let probe = FakeProbe::shared(64, |command| match command {
            [0x8F, ..] => Reply::Now(vec![0x8F]),
            _ => standard_reply(command, 64, 4),
        });
        let mut dap = CmsisDap::new_from_device(CmsisDapDevice::Fake(probe.clone())).unwrap();
        let sent = probe.lock().unwrap().sent.len();

        let maximum = dap.packet_size() - 1;

        assert!(
            dap.send_vendor_command(VENDOR_COMMAND, &vec![0x55; maximum + 1])
                .is_err()
        );
        assert_eq!(probe.lock().unwrap().sent.len(), sent);

        dap.send_vendor_command(VENDOR_COMMAND, &vec![0x55; maximum])
            .unwrap();
        assert_eq!(probe.lock().unwrap().sent.last().unwrap().len(), 64);
    }

    #[test]
    fn a_vendor_command_the_firmware_rejects_is_unsupported() {
        // The probe answers every command it does not know with `ID_DAP_Invalid`.
        let probe = FakeProbe::shared(64, |command| standard_reply(command, 64, 4));
        let mut dap = CmsisDap::new_from_device(CmsisDapDevice::Fake(probe)).unwrap();

        assert!(matches!(
            dap.send_vendor_command(VENDOR_COMMAND, &[]),
            Err(DebugProbeError::CommandNotSupportedByProbe { .. })
        ));
    }

    #[test]
    fn an_arm_interface_lends_its_cmsis_dap_probe() {
        use crate::architecture::arm::sequences::DefaultArmSequence;
        use crate::probe::Probe;
        use std::any::Any;

        let probe = FakeProbe::shared(64, |command| match command {
            [0x02, ..] => Reply::Now(vec![0x02, 1]),
            [id @ (0x04 | 0x11 | 0x12 | 0x13), ..] => Reply::Now(vec![*id, 0]),
            _ => standard_reply(command, 64, 4),
        });
        let mut probe = Probe::new(CmsisDap::new_from_device(CmsisDapDevice::Fake(probe)).unwrap());
        probe.attach_to_unspecified().unwrap();
        let mut interface = probe
            .try_into_arm_debug_interface(DefaultArmSequence::create())
            .unwrap_or_else(|_| panic!("no ARM interface"));

        let probe: &mut dyn Any = interface.driver_mut().unwrap();
        assert!(probe.downcast_mut::<CmsisDap>().is_some());
    }

    #[test]
    fn a_late_reply_does_not_answer_the_next_command() {
        late_reply_does_not_answer_the_next_command(true, PacketCountCommand {}, 1);
    }

    #[test]
    fn a_late_reply_does_not_answer_the_next_command_when_the_abort_waits() {
        // A late packet size next to the abort's `0xFF` would pass a check that accepts `0xFF`.
        late_reply_does_not_answer_the_next_command(false, PacketSizeCommand {}, 2);
    }

    fn late_reply_does_not_answer_the_next_command(
        abort_interrupts: bool,
        late: impl Request,
        rounds: usize,
    ) {
        let hold = Arc::new(AtomicBool::new(false));
        let probe = FakeProbe::shared(64, {
            let hold = hold.clone();
            move |command| match command {
                // A probe without `DAP_HostStatus` is in step all the same.
                [0x01, ..] => Reply::Now(vec![0xFF]),
                [0x07, ..] if !abort_interrupts => Reply::Now(vec![0xFF]),
                _ => match standard_reply(command, 64, 4) {
                    Reply::Now(reply) if hold.swap(false, Ordering::Relaxed) => Reply::Held(reply),
                    reply => reply,
                },
            }
        });
        probe.lock().unwrap().abort_interrupts = abort_interrupts;
        let mut dap = CmsisDap::new_from_device(CmsisDapDevice::Fake(probe.clone())).unwrap();

        hold.store(true, Ordering::Relaxed);
        assert!(matches!(
            commands::send_command(&mut dap.device, &late),
            Err(CmsisDapError::Send {
                source: SendError::Timeout,
                ..
            })
        ));

        // A late `DAP_Info` reply would read as a capability mask without SWD.
        let capabilities = commands::send_command(&mut dap.device, &CapabilitiesCommand {});
        assert!(capabilities.unwrap().swd_implemented);
        assert!(probe.lock().unwrap().owes_nothing());

        let aborts = probe.lock().unwrap().aborts();
        assert_eq!(aborts, rounds);
        let usb_timeout = probe.lock().unwrap().usb_timeout;
        assert_eq!(usb_timeout, DEFAULT_USB_TIMEOUT);
    }

    #[test]
    fn a_silent_probe_is_given_up_after_one_round() {
        let silent = Arc::new(AtomicBool::new(false));
        let probe = FakeProbe::shared(64, {
            let silent = silent.clone();
            move |command| {
                if silent.load(Ordering::Relaxed) {
                    Reply::None
                } else {
                    standard_reply(command, 64, 4)
                }
            }
        });
        let mut dap = CmsisDap::new_from_device(CmsisDapDevice::Fake(probe.clone())).unwrap();

        silent.store(true, Ordering::Relaxed);
        assert!(commands::send_command(&mut dap.device, &PacketCountCommand {}).is_err());

        let aborts = probe.lock().unwrap().aborts();
        assert_eq!(aborts, 1);
        let usb_timeout = probe.lock().unwrap().usb_timeout;
        assert_eq!(usb_timeout, DEFAULT_USB_TIMEOUT);
    }

    /// The `DAP_Info` packet size requests written to `probe`, with their USB timeouts.
    fn packet_size_requests(probe: &FakeProbe) -> Vec<std::time::Duration> {
        let requests = probe.sent.iter().zip(&probe.sent_timeouts);
        requests
            .filter(|(command, _)| command.starts_with(&[0x00, 0xFF]))
            .map(|(_, timeout)| *timeout)
            .collect()
    }

    #[test]
    fn the_packet_size_is_asked_once_with_the_full_usb_timeout() {
        let probe = FakeProbe::shared(64, |command| standard_reply(command, 512, 4));
        let dap = CmsisDap::new_from_device(CmsisDapDevice::Fake(probe.clone())).unwrap();
        assert_eq!(dap.packet_size(), 512);

        let probe = probe.lock().unwrap();
        assert_eq!(probe.max_packet_size, 512);
        assert_eq!(packet_size_requests(&probe), [DEFAULT_USB_TIMEOUT]);
    }

    #[test]
    fn a_probe_that_does_not_answer_the_packet_size_is_not_asked_again() {
        let probe = FakeProbe::shared(64, |command| match command {
            [0x00, 0xFF, ..] => Reply::None,
            _ => standard_reply(command, 64, 4),
        });
        let open = CmsisDap::new_from_device(CmsisDapDevice::Fake(probe.clone()));
        assert!(open.is_err());

        let probe = probe.lock().unwrap();
        assert_eq!(packet_size_requests(&probe), [DEFAULT_USB_TIMEOUT]);
    }

    #[test]
    fn dap_info_reads_each_string_by_its_id() {
        // Each string is the digit of the ID it answers, and 0x06 has none.
        let probe = FakeProbe::shared(64, |command| match command {
            [0x00, 0x06, ..] => Reply::Now(vec![0x00, 0x00]),
            [0x00, id @ 0x01..=0x09, ..] => Reply::Now(vec![0x00, 2, b'0' + id, 0]),
            _ => standard_reply(command, 64, 4),
        });
        let mut dap = CmsisDap::new_from_device(CmsisDapDevice::Fake(probe)).unwrap();

        let info = dap.dap_info().unwrap();

        let id = |digit: &str| Some(digit.to_owned());
        assert_eq!(
            info,
            DapInfo {
                vendor: id("1"),
                product: id("2"),
                serial_number: id("3"),
                protocol_version: id("4"),
                target_device_vendor: id("5"),
                target_device_name: None,
                target_board_vendor: id("7"),
                target_board_name: id("8"),
                product_firmware_version: id("9"),
            }
        );
    }

    const CJTAG: WireProtocol = WireProtocol::CJtag(CjtagActivation::Long);

    /// The USB product string of the CherryDAP firmware.
    const CHERRYDAP: &str = "CherryUSB CMSIS-DAP";

    /// A probe with this USB product string that reports SWD and JTAG, and `info1` as its second
    /// capability byte. It takes any port.
    fn dap_with(usb_product: &str, info1: u8) -> (CmsisDap, Arc<Mutex<FakeProbe>>) {
        let probe = FakeProbe::shared(64, move |command| match command {
            [0x00, 0xF0, ..] => Reply::Now(vec![0x00, 0x02, 0x03, info1]),
            [0x02, port, ..] => Reply::Now(vec![0x02, *port]),
            [id @ (0x04 | 0x11), ..] => Reply::Now(vec![*id, 0x00]),
            _ => standard_reply(command, 64, 4),
        });
        let mut dap = CmsisDap::new_from_device(CmsisDapDevice::Fake(probe.clone())).unwrap();
        dap.detect_cjtag(usb_product).unwrap();
        (dap, probe)
    }

    #[test]
    fn cjtag_is_selected_only_on_a_cherrydap_probe_that_announces_it() {
        // CMSIS-DAP reserves the bit, so it says nothing on other firmware. CherryDAP leaves it
        // clear when it is built without cJTAG.
        for (usb_product, info1) in [("DAPLink CMSIS-DAP", 0x02), (CHERRYDAP, 0x01)] {
            let (mut dap, _) = dap_with(usb_product, info1);
            assert!(matches!(
                DebugProbe::select_protocol(&mut dap, CJTAG),
                Err(DebugProbeError::UnsupportedProtocol(CJTAG))
            ));
        }

        let (mut dap, _) = dap_with(CHERRYDAP, 0x02);
        // The firmware has one activation sequence.
        let short = WireProtocol::CJtag(CjtagActivation::Short);
        assert!(DebugProbe::select_protocol(&mut dap, short).is_err());
        DebugProbe::select_protocol(&mut dap, CJTAG).unwrap();
    }

    #[test]
    fn a_cjtag_probe_connects_to_the_cjtag_port_and_is_not_set_up_for_swd() {
        let (mut dap, probe) = dap_with(CHERRYDAP, 0x02);
        DebugProbe::select_protocol(&mut dap, CJTAG).unwrap();
        DebugProbe::attach(&mut dap).unwrap();
        assert_eq!(dap.protocol, Some(CJTAG));

        let ids = |id| {
            let sent = &probe.lock().unwrap().sent;
            sent.iter()
                .filter(|c| c[0] == id)
                .cloned()
                .collect::<Vec<_>>()
        };
        assert!(matches!(ids(0x02).as_slice(), [connect] if connect[1] == 0x03));
        // No `DAP_SWD_Configure`.
        assert!(ids(0x13).is_empty());
        assert!(Box::new(dap).try_as_swd_probe().is_err());
    }
}
