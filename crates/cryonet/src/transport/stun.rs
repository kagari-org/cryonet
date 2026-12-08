use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result, anyhow};
use bytecodec::{DecodeExt, EncodeExt};
use stun_codec::{
    Message, MessageClass, MessageDecoder, MessageEncoder, TransactionId,
    rfc5389::{
        Attribute,
        attributes::{Fingerprint, MessageIntegrity, Username, XorMappedAddress},
        methods::BINDING,
    },
};
use tokio::net::UdpSocket;
use tracing::debug;

pub(crate) fn random_txid() -> [u8; 12] {
    rand::random()
}

pub(crate) fn is_stun(data: &[u8]) -> bool {
    data.len() >= 20 && data[0] & 0xc0 == 0 && data[4..8] == [0x21, 0x12, 0xa4, 0x42]
}

fn encode(message: Message<Attribute>) -> Result<Vec<u8>> {
    MessageEncoder::new()
        .encode_into_bytes(message)
        .map_err(|err| anyhow!("failed to encode STUN message: {err:?}"))
}

fn decode(data: &[u8]) -> Result<Message<Attribute>> {
    let decoded = MessageDecoder::<Attribute>::new()
        .decode_from_bytes(data)
        .map_err(|err| anyhow!("failed to decode STUN message: {err:?}"))?;
    decoded.map_err(|err| anyhow!("broken STUN message: {err:?}"))
}

fn with_fingerprint(mut message: Message<Attribute>) -> Result<Message<Attribute>> {
    let fingerprint = Fingerprint::new(&message)?;
    message.add_attribute(Attribute::from(fingerprint));
    Ok(message)
}

pub(crate) fn binding_request(txid: [u8; 12]) -> Result<Vec<u8>> {
    let message =
        Message::<Attribute>::new(MessageClass::Request, BINDING, TransactionId::new(txid));
    encode(with_fingerprint(message)?)
}

pub(crate) fn probe_request(txid: [u8; 12], username: &str, password: &str) -> Result<Vec<u8>> {
    let mut message =
        Message::<Attribute>::new(MessageClass::Request, BINDING, TransactionId::new(txid));
    message.add_attribute(Attribute::from(Username::new(username.to_owned())?));
    let integrity = MessageIntegrity::new_short_term_credential(&message, password)?;
    message.add_attribute(Attribute::from(integrity));
    encode(with_fingerprint(message)?)
}

pub(crate) fn probe_response(
    txid: [u8; 12],
    source: SocketAddr,
    password: &str,
) -> Result<Vec<u8>> {
    let mut message = Message::<Attribute>::new(
        MessageClass::SuccessResponse,
        BINDING,
        TransactionId::new(txid),
    );
    message.add_attribute(Attribute::from(XorMappedAddress::new(source)));
    let integrity = MessageIntegrity::new_short_term_credential(&message, password)?;
    message.add_attribute(Attribute::from(integrity));
    encode(with_fingerprint(message)?)
}

pub(crate) fn peek(data: &[u8]) -> Option<(MessageClass, [u8; 12])> {
    if !is_stun(data) {
        return None;
    }
    let msg_type = u16::from_be_bytes([data[0], data[1]]);
    if msg_type & 0x3eef != 0x0001 {
        return None;
    }
    let class = match msg_type & 0x0110 {
        0x0000 => MessageClass::Request,
        0x0010 => MessageClass::Indication,
        0x0100 => MessageClass::SuccessResponse,
        0x0110 => MessageClass::ErrorResponse,
        _ => return None,
    };
    let mut txid = [0u8; 12];
    txid.copy_from_slice(&data[8..20]);
    Some((class, txid))
}

pub(crate) fn parse_probe_request(data: &[u8]) -> Result<(TransactionId, String)> {
    let message = decode(data)?;
    if message.class() != MessageClass::Request || message.method() != BINDING {
        return Err(anyhow!("not a STUN Binding request"));
    }
    let username = message
        .get_attribute::<Username>()
        .ok_or_else(|| anyhow!("probe request without USERNAME"))?;
    Ok((message.transaction_id(), username.name().to_owned()))
}

pub(crate) fn verify_probe_request(data: &[u8], password: &str) -> Result<[u8; 12]> {
    let message = decode(data)?;
    if message.class() != MessageClass::Request || message.method() != BINDING {
        return Err(anyhow!("not a STUN Binding request"));
    }
    let integrity = message
        .get_attribute::<MessageIntegrity>()
        .ok_or_else(|| anyhow!("probe request without MESSAGE-INTEGRITY"))?;
    integrity
        .check_short_term_credential(password)
        .map_err(|err| anyhow!("probe MESSAGE-INTEGRITY mismatch: {err:?}"))?;
    let txid = *message.transaction_id().as_bytes();
    let mut out = [0u8; 12];
    out.copy_from_slice(&txid);
    Ok(out)
}

pub(crate) fn parse_probe_response(data: &[u8], password: &str) -> Result<([u8; 12], SocketAddr)> {
    let message = decode(data)?;
    if message.class() != MessageClass::SuccessResponse || message.method() != BINDING {
        return Err(anyhow!("not a STUN Binding success response"));
    }
    let integrity = message
        .get_attribute::<MessageIntegrity>()
        .ok_or_else(|| anyhow!("probe response without MESSAGE-INTEGRITY"))?;
    integrity
        .check_short_term_credential(password)
        .map_err(|err| anyhow!("probe response MESSAGE-INTEGRITY mismatch: {err:?}"))?;
    let mapped = message
        .get_attribute::<XorMappedAddress>()
        .ok_or_else(|| anyhow!("probe response without XOR-MAPPED-ADDRESS"))?;
    let txid = *message.transaction_id().as_bytes();
    let mut out = [0u8; 12];
    out.copy_from_slice(&txid);
    Ok((out, mapped.address()))
}

pub(crate) async fn discover(
    socket: &UdpSocket,
    server: SocketAddr,
    timeout: Duration,
) -> Result<SocketAddr> {
    let txid = random_txid();
    let request = binding_request(txid)?;
    socket
        .send_to(&request, server)
        .await
        .with_context(|| format!("failed to send STUN Binding to {server}"))?;
    let mut buf = [0u8; 2048];
    loop {
        let (len, from) = tokio::time::timeout(timeout, socket.recv_from(&mut buf))
            .await
            .map_err(|_| anyhow!("STUN Binding to {server} timed out"))??;
        if from != server {
            debug!("ignoring STUN response from unexpected source {from}");
            continue;
        }
        let message = match decode(&buf[..len]) {
            Ok(message) => message,
            Err(err) => {
                debug!("failed to decode STUN response from {from}: {err}");
                continue;
            }
        };
        if message.class() != MessageClass::SuccessResponse || message.method() != BINDING {
            continue;
        }
        if *message.transaction_id().as_bytes() != txid {
            continue;
        }
        if let Some(mapped) = message.get_attribute::<XorMappedAddress>() {
            return Ok(mapped.address());
        }
    }
}
