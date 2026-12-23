//! The one SDP question a HID host has: what is your report descriptor?
//!
//! A Bluetooth Classic HID device publishes its report descriptor in the
//! `HIDDescriptorList` attribute (0x0206) of its Human Interface Device
//! service record (HID profile 1.1, section 5.3.4). This asks for that
//! attribute with a Service Search Attribute request (Core specification,
//! Vol 3, Part B, section 4.7) and picks the descriptor out of the answer.

/// Service class of a HID device.
pub const HID_SERVICE: u16 = 0x1124;
/// The attribute that holds the report descriptor.
pub const HID_DESCRIPTOR_LIST: u16 = 0x0206;
/// Class descriptor type "report".
const REPORT_DESCRIPTOR: u8 = 0x22;

const ERROR_RESPONSE: u8 = 0x01;
const SEARCH_ATTRIBUTE_REQUEST: u8 = 0x06;
const SEARCH_ATTRIBUTE_RESPONSE: u8 = 0x07;

/// A server's continuation state is at most 16 bytes.
pub const MAX_CONTINUATION: usize = 16;
/// Room for the longest request.
pub const MAX_REQUEST: usize = 20 + MAX_CONTINUATION;

/// Writes the request for the report descriptor into `out` and returns its
/// length. `continuation` is empty for the first request, and what the last
/// response ended with for the following ones.
pub fn request(transaction: u16, continuation: &[u8], out: &mut [u8; MAX_REQUEST]) -> usize {
    let continuation = &continuation[..continuation.len().min(MAX_CONTINUATION)];
    let body: [u8; 12] = [
        0x35, 0x03, 0x19, (HID_SERVICE >> 8) as u8, HID_SERVICE as u8, // services: [HID]
        0xFF, 0xFF, // as many bytes as fit
        0x35, 0x03, 0x09, (HID_DESCRIPTOR_LIST >> 8) as u8, HID_DESCRIPTOR_LIST as u8, // attributes: [0x0206]
    ];
    let len = body.len() + 1 + continuation.len();
    out[0] = SEARCH_ATTRIBUTE_REQUEST;
    out[1..3].copy_from_slice(&transaction.to_be_bytes());
    out[3..5].copy_from_slice(&(len as u16).to_be_bytes());
    out[5..17].copy_from_slice(&body);
    out[17] = continuation.len() as u8;
    out[18..18 + continuation.len()].copy_from_slice(continuation);
    5 + len
}

/// One response to [`request`].
#[derive(Debug, PartialEq, Eq)]
pub enum Response<'a> {
    /// Part of the answer, and the continuation state to ask for the rest
    /// with (empty: this was the last part).
    Part { bytes: &'a [u8], continuation: &'a [u8] },
    /// The device refused, or sent something else.
    Failed,
}

pub fn response(pdu: &[u8]) -> Response<'_> {
    let part = || {
        if *pdu.first()? != SEARCH_ATTRIBUTE_RESPONSE {
            return None;
        }
        let count = usize::from(u16::from_be_bytes([*pdu.get(5)?, *pdu.get(6)?]));
        let bytes = pdu.get(7..7 + count)?;
        let state = usize::from(*pdu.get(7 + count)?);
        let continuation = pdu.get(8 + count..8 + count + state)?;
        (state <= MAX_CONTINUATION).then_some(Response::Part { bytes, continuation })
    };
    match pdu.first() {
        Some(&ERROR_RESPONSE) | None => Response::Failed,
        _ => part().unwrap_or(Response::Failed),
    }
}

const UINT: u8 = 1;
const TEXT: u8 = 4;
const SEQUENCE: u8 = 6;

/// Splits one data element off the front: its type, its contents, and what
/// follows it.
fn element(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let header = *data.first()?;
    let kind = header >> 3;
    let be = |n: usize| data.get(1..1 + n).map(|b| b.iter().fold(0usize, |v, b| v << 8 | usize::from(*b)));
    let (start, len): (usize, usize) = match header & 7 {
        0 => (1, if kind == 0 { 0 } else { 1 }),
        1 => (1, 2),
        2 => (1, 4),
        3 => (1, 8),
        4 => (1, 16),
        5 => (2, be(1)?),
        6 => (3, be(2)?),
        _ => (5, be(4)?),
    };
    let contents = data.get(start..start.checked_add(len)?)?;
    Some((kind, contents, &data[start + len..]))
}

/// Finds the report descriptor in the collected answer: a list with one
/// attribute list per matching service record.
pub fn report_descriptor(answer: &[u8]) -> Option<&[u8]> {
    let (SEQUENCE, mut records, _) = element(answer)? else { return None };
    while let Some((kind, record, rest)) = element(records) {
        records = rest;
        if kind != SEQUENCE {
            continue;
        }
        // Attribute ID and value, in turns.
        let mut attributes = record;
        while let Some((id_kind, id, rest)) = element(attributes) {
            let Some((value_kind, value, rest)) = element(rest) else { break };
            attributes = rest;
            if id_kind != UINT || id != HID_DESCRIPTOR_LIST.to_be_bytes() || value_kind != SEQUENCE {
                continue;
            }
            // A list of (descriptor type, descriptor).
            let mut descriptors = value;
            while let Some((kind, descriptor, rest)) = element(descriptors) {
                descriptors = rest;
                if kind != SEQUENCE {
                    continue;
                }
                let Some((UINT, [REPORT_DESCRIPTOR], rest)) = element(descriptor) else { continue };
                if let Some((TEXT, bytes, _)) = element(rest) {
                    return Some(bytes);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn builds_requests() {
        let mut out = [0; MAX_REQUEST];
        let n = request(7, &[], &mut out);
        assert_eq!(
            &out[..n],
            &[0x06, 0, 7, 0, 13, 0x35, 3, 0x19, 0x11, 0x24, 0xFF, 0xFF, 0x35, 3, 0x09, 0x02, 0x06, 0]
        );
        let n = request(8, &[1, 2], &mut out);
        assert_eq!(&out[..5], &[0x06, 0, 8, 0, 15]);
        assert_eq!(&out[17..n], &[2, 1, 2]);
    }

    #[test]
    fn splits_responses() {
        let pdu = [0x07, 0, 7, 0, 6, 0, 3, 0xA, 0xB, 0xC, 2, 0x55, 0x66];
        assert_eq!(response(&pdu), Response::Part { bytes: &[0xA, 0xB, 0xC], continuation: &[0x55, 0x66] });
        assert_eq!(response(&[0x01, 0, 7, 0, 2, 0, 3]), Response::Failed);
        // Says three bytes, has two.
        assert_eq!(response(&[0x07, 0, 7, 0, 6, 0, 3, 0xA, 0xB]), Response::Failed);
        assert_eq!(response(&[]), Response::Failed);
    }

    fn seq(parts: &[&[u8]]) -> Vec<u8> {
        let body: Vec<u8> = parts.concat();
        let mut out = if body.len() < 256 {
            vec![0x35, body.len() as u8]
        } else {
            vec![0x36, (body.len() >> 8) as u8, body.len() as u8]
        };
        out.extend(body);
        out
    }

    #[test]
    fn finds_the_descriptor() {
        let descriptor: Vec<u8> = (0..300u16).map(|n| n as u8).collect();
        let mut text = vec![0x26, 0x01, 0x2C];
        text.extend(&descriptor);
        let list = seq(&[&seq(&[&[0x08, 0x22], &text])]);
        // A record with another attribute before the one we want.
        let record = seq(&[&[0x09, 0x02, 0x01], &[0x09, 0x01, 0x11], &[0x09, 0x02, 0x06], &list]);
        let answer = seq(&[&record]);
        assert_eq!(report_descriptor(&answer), Some(&descriptor[..]));
    }

    #[test]
    fn no_descriptor() {
        // No matching record.
        assert_eq!(report_descriptor(&[0x35, 0x00]), None);
        // A record without the attribute.
        let answer = seq(&[&seq(&[&[0x09, 0x00, 0x01], &[0x35, 0x03, 0x19, 0x11, 0x24]])]);
        assert_eq!(report_descriptor(&answer), None);
        // Cut off in the middle.
        let list = seq(&[&seq(&[&[0x08, 0x22], &[0x25, 0x04, 1, 2, 3, 4]])]);
        let answer = seq(&[&seq(&[&[0x09, 0x02, 0x06], &list])]);
        assert_eq!(report_descriptor(&answer), Some(&[1u8, 2, 3, 4][..]));
        assert_eq!(report_descriptor(&answer[..answer.len() - 2]), None);
        assert_eq!(report_descriptor(&[]), None);
    }
}
