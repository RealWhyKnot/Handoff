use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelReady {
    pub tunnel_id: String,
    pub host_addr: String,
    pub host_port: i64,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub(super) struct WireFrame {
    #[serde(default, deserialize_with = "null_default")]
    pub(super) kind: String,
    #[serde(
        default,
        deserialize_with = "null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub(super) stream_id: String,
    #[serde(
        default,
        deserialize_with = "null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub(super) tunnel_id: String,
    #[serde(
        default,
        deserialize_with = "null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub(super) data_base64: String,
    #[serde(
        default,
        deserialize_with = "null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub(super) reason: String,
    #[serde(
        default,
        deserialize_with = "null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub(super) message: String,
    #[serde(
        default,
        deserialize_with = "null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub(super) host_addr: String,
    #[serde(
        default,
        deserialize_with = "null_default",
        skip_serializing_if = "is_default"
    )]
    pub(super) host_port: i64,
}

fn null_default<'de, Deser, Val>(deserializer: Deser) -> Result<Val, Deser::Error>
where
    Deser: serde::Deserializer<'de>,
    Val: Default + Deserialize<'de>,
{
    Ok(Option::<Val>::deserialize(deserializer)?.unwrap_or_default())
}

fn is_default<Val: Default + PartialEq>(value: &Val) -> bool {
    *value == Val::default()
}

impl WireFrame {
    pub(super) fn kind(kind: &str) -> WireFrame {
        WireFrame {
            kind: kind.to_string(),
            ..WireFrame::default()
        }
    }
}
