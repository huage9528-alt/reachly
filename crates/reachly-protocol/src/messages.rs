use prost::{Message, Oneof};

#[derive(Clone, PartialEq, Message)]
pub struct Envelope {
    #[prost(uint32, tag = "1")]
    pub protocol_version: u32,
    #[prost(uint64, tag = "2")]
    pub message_id: u64,
    #[prost(oneof = "envelope::Body", tags = "10,11,12,13,14,15,16,17,18,19,20,21")]
    pub body: Option<envelope::Body>,
}

impl Envelope {
    pub fn new(body: envelope::Body, message_id: u64) -> Self {
        Self {
            protocol_version: crate::PROTOCOL_VERSION,
            message_id,
            body: Some(body),
        }
    }
}

pub mod envelope {
    use super::*;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Body {
        #[prost(message, tag = "10")]
        RegisterRequest(RegisterRequest),
        #[prost(message, tag = "11")]
        RegisterResponse(RegisterResponse),
        #[prost(message, tag = "12")]
        ConnectRequest(ConnectRequest),
        #[prost(message, tag = "13")]
        ConnectResponse(ConnectResponse),
        #[prost(message, tag = "14")]
        AuthChallenge(AuthChallenge),
        #[prost(message, tag = "15")]
        AuthResponse(AuthResponse),
        #[prost(message, tag = "16")]
        AuthResult(AuthResult),
        #[prost(message, tag = "17")]
        SessionDescription(SessionDescription),
        #[prost(message, tag = "18")]
        IceCandidate(IceCandidate),
        #[prost(message, tag = "19")]
        TurnCredentials(TurnCredentials),
        #[prost(message, tag = "20")]
        Heartbeat(Heartbeat),
        #[prost(message, tag = "21")]
        Abort(Abort),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct RegisterRequest {
    #[prost(bytes = "vec", tag = "1")]
    pub public_key: Vec<u8>,
    #[prost(string, tag = "2")]
    pub device_id: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct RegisterResponse {
    #[prost(bool, tag = "1")]
    pub ok: bool,
    #[prost(string, tag = "2")]
    pub error: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ConnectRequest {
    #[prost(string, tag = "1")]
    pub target_device_id: String,
    #[prost(bytes = "vec", tag = "2")]
    pub nonce: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ConnectResponse {
    #[prost(bool, tag = "1")]
    pub ok: bool,
    #[prost(string, tag = "2")]
    pub error: String,
    #[prost(string, tag = "3")]
    pub session_id: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct AuthChallenge {
    #[prost(string, tag = "1")]
    pub session_id: String,
    #[prost(bytes = "vec", tag = "2")]
    pub nonce: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct AuthResponse {
    #[prost(string, tag = "1")]
    pub session_id: String,
    #[prost(bytes = "vec", tag = "2")]
    pub proof: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct AuthResult {
    #[prost(string, tag = "1")]
    pub session_id: String,
    #[prost(bool, tag = "2")]
    pub ok: bool,
    #[prost(string, tag = "3")]
    pub error: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ::prost::Enumeration)]
#[repr(i32)]
pub enum SdpType {
    Unspecified = 0,
    Offer = 1,
    Answer = 2,
}

#[derive(Clone, PartialEq, Message)]
pub struct SessionDescription {
    #[prost(string, tag = "1")]
    pub session_id: String,
    #[prost(enumeration = "SdpType", tag = "2")]
    pub sdp_type: i32,
    #[prost(string, tag = "3")]
    pub sdp: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct IceCandidate {
    #[prost(string, tag = "1")]
    pub session_id: String,
    #[prost(string, tag = "2")]
    pub candidate: String,
    #[prost(string, tag = "3")]
    pub sdp_mid: String,
    #[prost(uint32, tag = "4")]
    pub sdp_mline_index: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct TurnCredentials {
    #[prost(string, tag = "1")]
    pub username: String,
    #[prost(string, tag = "2")]
    pub password: String,
    #[prost(uint32, tag = "3")]
    pub ttl_seconds: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct Heartbeat {
    #[prost(uint64, tag = "1")]
    pub seq: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct Abort {
    #[prost(string, tag = "1")]
    pub session_id: String,
    #[prost(string, tag = "2")]
    pub reason: String,
}
