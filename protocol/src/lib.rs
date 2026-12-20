use serde::{Deserialize, Serialize};
use url::Url;
use uuid::Uuid;

pub const BINDING_SCHEMA: u32 = 1;
pub const CONTROL_PATH: &str = "/ws/v1/control";
pub const SCREEN_PATH: &str = "/ws/v1/screen";
pub const SCREEN_WIDTH: usize = 640;
pub const SCREEN_HEIGHT: usize = 360;
pub const SCREEN_FRAME_BYTES: usize = SCREEN_WIDTH * SCREEN_HEIGHT * 4;
pub const MAX_SCREEN_INPUT: usize = 32;
pub const INSTANCE_PATH: &str = "/api/v1/instance";
pub const MAX_CONTROL_MESSAGE: usize = 64 * 1024;
pub const VERSION: u32 = 1;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceBinding {
    pub schema_version: u32,
    pub instance_id: Uuid,
    pub display_name: String,
    pub public_base_url: Url,
}

impl InstanceBinding {
    pub fn is_valid(&self) -> bool {
        self.schema_version == BINDING_SCHEMA
            && !self.instance_id.is_nil()
            && valid_display_name(&self.display_name)
            && valid_public_url(&self.public_base_url)
    }
}

pub fn valid_display_name(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 128 && !name.chars().any(char::is_control)
}

pub fn valid_public_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct InstanceInfo {
    pub display_name: String,
    pub instance_id: Uuid,
    pub release_version: String,
    pub protocol_min: u32,
    pub protocol_max: u32,
}

pub fn supports_version(min: u32, max: u32) -> bool {
    min > 0 && (min..=max).contains(&VERSION)
}

pub fn valid_release_version(version: &str) -> bool {
    let parts = version.split('.');
    version.len() <= 17
        && parts.clone().count() == 3
        && parts.into_iter().all(|part| {
            !part.is_empty()
                && part.bytes().all(|byte| byte.is_ascii_digit())
                && (part.len() == 1 || !part.starts_with('0'))
                && part.parse::<u16>().is_ok()
        })
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, prost::Enumeration)]
#[serde(rename_all = "snake_case")]
#[repr(i32)]
pub enum Platform {
    Windows = 1,
    Macos = 2,
    Ubuntu = 3,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Hello {
    #[prost(bytes = "vec", tag = "1")]
    pub instance_id: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    pub installation_id: Vec<u8>,
    #[prost(string, tag = "3")]
    pub client_version: String,
    #[prost(enumeration = "Platform", tag = "4")]
    pub platform: i32,
    #[prost(uint32, tag = "5")]
    pub protocol_min: u32,
    #[prost(uint32, tag = "6")]
    pub protocol_max: u32,
    #[prost(bool, tag = "7")]
    pub screen_stream: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Welcome {
    #[prost(bytes = "vec", tag = "1")]
    pub instance_id: Vec<u8>,
    #[prost(uint32, tag = "2")]
    pub protocol_version: u32,
    #[prost(bool, tag = "3")]
    pub assistance_signaling: bool,
}

pub const MAX_ASSISTANCE_MESSAGE: usize = 256;

#[derive(Clone, PartialEq, Deserialize, Serialize, prost::Message)]
pub struct AssistanceCommand {
    #[prost(enumeration = "AssistanceAction", tag = "1")]
    pub action: i32,
    #[prost(string, tag = "2")]
    pub code: String,
    #[prost(string, tag = "3")]
    pub password: String,
    #[prost(string, tag = "4")]
    pub request_id: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, prost::Enumeration)]
#[repr(i32)]
pub enum AssistanceAction {
    Create = 1,
    Join = 2,
    AcceptView = 3,
    Decline = 4,
    End = 5,
    AcceptControl = 6,
}

#[derive(Clone, PartialEq, Deserialize, Serialize, prost::Message)]
pub struct AssistanceEvent {
    #[prost(enumeration = "AssistanceStatus", tag = "1")]
    pub status: i32,
    #[prost(string, tag = "2")]
    pub code: String,
    #[prost(string, tag = "3")]
    pub password: String,
    #[prost(string, tag = "4")]
    pub request_id: String,
    #[prost(uint32, tag = "5")]
    pub seconds_remaining: u32,
    #[prost(string, tag = "6")]
    pub screen_ticket: String,
    #[prost(bool, tag = "7")]
    pub screen_sender: bool,
    #[prost(bool, tag = "8")]
    pub screen_control: bool,
}

#[derive(Clone, PartialEq, Deserialize, Serialize, prost::Message)]
pub struct ScreenInput {
    #[prost(enumeration = "ScreenInputKind", tag = "1")]
    pub kind: i32,
    #[prost(uint32, tag = "2")]
    pub x: u32,
    #[prost(uint32, tag = "3")]
    pub y: u32,
    #[prost(uint32, tag = "4")]
    pub character: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, prost::Enumeration)]
#[repr(i32)]
pub enum ScreenInputKind {
    Move = 1,
    Click = 2,
    Character = 3,
}

impl ScreenInput {
    pub fn is_valid(&self) -> bool {
        match ScreenInputKind::try_from(self.kind) {
            Ok(ScreenInputKind::Move | ScreenInputKind::Click) => {
                self.x < SCREEN_WIDTH as u32 && self.y < SCREEN_HEIGHT as u32 && self.character == 0
            }
            Ok(ScreenInputKind::Character) => {
                self.x == 0
                    && self.y == 0
                    && char::from_u32(self.character).is_some_and(|character| {
                        (!character.is_control() && character != '\u{7f}')
                            || matches!(character, '\n' | '\u{8}')
                    })
            }
            Err(_) => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, prost::Enumeration)]
#[repr(i32)]
pub enum AssistanceStatus {
    Invitation = 1,
    AwaitingHost = 2,
    LocalApprovalNeeded = 3,
    ViewingApproved = 4,
    Closed = 5,
    CredentialsUnavailable = 6,
    Busy = 7,
}
