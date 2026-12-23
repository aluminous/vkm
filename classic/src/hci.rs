//! The HCI commands and events of BR/EDR that the host uses, as bytes
//! (Core specification, Vol 4, Part E, section 7).

/// Command opcodes.
pub mod op {
    pub const INQUIRY: u16 = 0x0401;
    pub const INQUIRY_CANCEL: u16 = 0x0402;
    pub const CREATE_CONNECTION: u16 = 0x0405;
    pub const DISCONNECT: u16 = 0x0406;
    pub const ACCEPT_CONNECTION: u16 = 0x0409;
    pub const REJECT_CONNECTION: u16 = 0x040A;
    pub const LINK_KEY_REPLY: u16 = 0x040B;
    pub const LINK_KEY_NEGATIVE_REPLY: u16 = 0x040C;
    pub const PIN_CODE_REPLY: u16 = 0x040D;
    pub const PIN_CODE_NEGATIVE_REPLY: u16 = 0x040E;
    pub const AUTHENTICATION_REQUESTED: u16 = 0x0411;
    pub const SET_CONNECTION_ENCRYPTION: u16 = 0x0413;
    pub const REMOTE_NAME_REQUEST: u16 = 0x0419;
    pub const IO_CAPABILITY_REPLY: u16 = 0x042B;
    pub const USER_CONFIRMATION_REPLY: u16 = 0x042C;
    pub const USER_CONFIRMATION_NEGATIVE_REPLY: u16 = 0x042D;
    pub const USER_PASSKEY_NEGATIVE_REPLY: u16 = 0x042F;
    pub const IO_CAPABILITY_NEGATIVE_REPLY: u16 = 0x0434;
    pub const WRITE_DEFAULT_LINK_POLICY: u16 = 0x080F;
    pub const SET_EVENT_MASK: u16 = 0x0C01;
    pub const RESET: u16 = 0x0C03;
    pub const WRITE_LOCAL_NAME: u16 = 0x0C13;
    pub const WRITE_SCAN_ENABLE: u16 = 0x0C1A;
    pub const WRITE_CLASS_OF_DEVICE: u16 = 0x0C24;
    pub const HOST_BUFFER_SIZE: u16 = 0x0C33;
    pub const HOST_NUMBER_OF_COMPLETED_PACKETS: u16 = 0x0C35;
    pub const WRITE_INQUIRY_MODE: u16 = 0x0C45;
    pub const WRITE_SIMPLE_PAIRING_MODE: u16 = 0x0C56;
    pub const READ_BUFFER_SIZE: u16 = 0x1005;
    pub const READ_BD_ADDR: u16 = 0x1009;
}

/// Event codes.
pub mod ev {
    pub const INQUIRY_COMPLETE: u8 = 0x01;
    pub const INQUIRY_RESULT: u8 = 0x02;
    pub const CONNECTION_COMPLETE: u8 = 0x03;
    pub const CONNECTION_REQUEST: u8 = 0x04;
    pub const DISCONNECTION_COMPLETE: u8 = 0x05;
    pub const AUTHENTICATION_COMPLETE: u8 = 0x06;
    pub const REMOTE_NAME_REQUEST_COMPLETE: u8 = 0x07;
    pub const ENCRYPTION_CHANGE: u8 = 0x08;
    pub const COMMAND_COMPLETE: u8 = 0x0E;
    pub const COMMAND_STATUS: u8 = 0x0F;
    pub const NUMBER_OF_COMPLETED_PACKETS: u8 = 0x13;
    pub const PIN_CODE_REQUEST: u8 = 0x16;
    pub const LINK_KEY_REQUEST: u8 = 0x17;
    pub const LINK_KEY_NOTIFICATION: u8 = 0x18;
    pub const INQUIRY_RESULT_WITH_RSSI: u8 = 0x22;
    pub const EXTENDED_INQUIRY_RESULT: u8 = 0x2F;
    pub const ENCRYPTION_KEY_REFRESH_COMPLETE: u8 = 0x30;
    pub const IO_CAPABILITY_REQUEST: u8 = 0x31;
    pub const IO_CAPABILITY_RESPONSE: u8 = 0x32;
    pub const USER_CONFIRMATION_REQUEST: u8 = 0x33;
    pub const USER_PASSKEY_REQUEST: u8 = 0x34;
    pub const SIMPLE_PAIRING_COMPLETE: u8 = 0x36;
    pub const USER_PASSKEY_NOTIFICATION: u8 = 0x3B;
    pub const LE_META: u8 = 0x3E;
}

/// Status and reason codes.
pub mod status {
    pub const SUCCESS: u8 = 0x00;
    pub const PAGE_TIMEOUT: u8 = 0x04;
    pub const AUTHENTICATION_FAILURE: u8 = 0x05;
    pub const KEY_MISSING: u8 = 0x06;
    pub const LIMITED_RESOURCES: u8 = 0x0D;
    pub const UNACCEPTABLE_ADDRESS: u8 = 0x0F;
    pub const REMOTE_USER_TERMINATED: u8 = 0x13;
    pub const PAIRING_NOT_ALLOWED: u8 = 0x18;
}

/// The events a BR/EDR host wants, as the parameter of `Set_Event_Mask`:
/// inquiry, connections, authentication, encryption, pairing (legacy and
/// Secure Simple Pairing) and hardware errors. A Bluetooth LE host on the
/// same controller adds its own.
pub const EVENT_MASK: [u8; 8] = [
    0xFF, // inquiry complete/result, connection complete/request, disconnection, authentication, name, encryption
    0x80, // hardware error
    0xE0, // PIN code request, link key request, link key notification
    0x02, // data buffer overflow
    0x02, // inquiry result with RSSI
    0xC0, // extended inquiry result, encryption key refresh
    0x2F, // IO capability request/response, user confirmation, user passkey request, simple pairing complete
    0x04, // user passkey notification
];

/// The longest command there is: opcode, length and 255 bytes.
pub const MAX_COMMAND: usize = 258;

/// A command for the controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cmd {
    pub opcode: u16,
    len: u8,
    params: [u8; Cmd::PARAMS],
}

impl Cmd {
    /// The longest parameters kept: those of `PIN_Code_Request_Reply`.
    const PARAMS: usize = 23;

    pub fn new(opcode: u16, params: &[u8]) -> Self {
        let mut cmd = Self { opcode, len: params.len() as u8, params: [0; Self::PARAMS] };
        cmd.params[..params.len()].copy_from_slice(params);
        cmd
    }

    pub fn params(&self) -> &[u8] {
        &self.params[..self.len as usize]
    }

    /// The command as it goes to the controller, without the packet
    /// indicator of the UART transport. Returns its length.
    pub fn encode(&self, out: &mut [u8; MAX_COMMAND]) -> usize {
        // The name is the one parameter of 248 bytes, zero-padded.
        let len = if self.opcode == op::WRITE_LOCAL_NAME { 248 } else { self.len as usize };
        out[..2].copy_from_slice(&self.opcode.to_le_bytes());
        out[2] = len as u8;
        out[3..3 + len].fill(0);
        out[3..3 + self.len as usize].copy_from_slice(self.params());
        3 + len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_a_command() {
        let mut out = [0xAA; MAX_COMMAND];
        let n = Cmd::new(op::WRITE_SCAN_ENABLE, &[0x02]).encode(&mut out);
        assert_eq!(&out[..n], &[0x1A, 0x0C, 0x01, 0x02]);
    }

    #[test]
    fn pads_the_name() {
        let mut out = [0xAA; MAX_COMMAND];
        let n = Cmd::new(op::WRITE_LOCAL_NAME, b"VKM").encode(&mut out);
        assert_eq!(n, 251);
        assert_eq!(&out[..7], &[0x13, 0x0C, 248, b'V', b'K', b'M', 0]);
        assert!(out[6..n].iter().all(|b| *b == 0));
    }
}
