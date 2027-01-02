use super::super::{CommandId, Request, SendError};

#[derive(Clone, Copy, Debug)]
pub enum ConnectRequest {
    DefaultPort = 0x00,
    Swd = 0x01,
    Jtag = 0x02,
    /// Not part of CMSIS-DAP. The CherryDAP firmware takes this port and activates the target in
    /// the OScan1 scan format.
    CJtag = 0x03,
}

impl Request for ConnectRequest {
    fn command(&self) -> CommandId {
        CommandId::Connect
    }

    type Response = ConnectResponse;

    fn to_bytes(&self, buffer: &mut [u8]) -> Result<usize, SendError> {
        buffer[0] = *self as u8;
        Ok(1)
    }

    fn parse_response(&self, buffer: &[u8]) -> Result<Self::Response, SendError> {
        match buffer[0] {
            0 => Ok(ConnectResponse::InitFailed),
            1 => Ok(ConnectResponse::SuccessfulInitForSWD),
            2 => Ok(ConnectResponse::SuccessfulInitForJTAG),
            3 => Ok(ConnectResponse::SuccessfulInitForCJTAG),
            other => Err(SendError::ConnectResponseError(other)),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ConnectResponse {
    InitFailed = 0x00,
    SuccessfulInitForSWD = 0x01,
    SuccessfulInitForJTAG = 0x02,
    SuccessfulInitForCJTAG = 0x03,
}
