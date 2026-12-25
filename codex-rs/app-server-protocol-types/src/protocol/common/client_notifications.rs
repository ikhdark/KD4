//! Owns the registry of notifications a client can send to the server.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use strum_macros::Display;
use ts_rs::TS;

use crate::JSONRPCNotification;
use crate::protocol::v2;
use crate::schema_support::RawSchemaEntry;

/// Notifications sent from the client to the server.
macro_rules! client_notification_definitions {
    (@params) => {
        None
    };
    (@params $value:ident) => {
        Some(serde_json::to_value($value)?)
    };
    (
        $(
            $(#[$variant_meta:meta])*
            $variant:ident => $wire:literal $( ( $value:ident : $payload:ty ) )?
        ),* $(,)?
    ) => {
        #[derive(Serialize, Deserialize, Debug, Clone, JsonSchema, TS, Display)]
        #[serde(tag = "method", content = "params", rename_all = "camelCase")]
        #[strum(serialize_all = "camelCase")]
        pub enum ClientNotification {
            $(
                $(#[$variant_meta])*
                #[serde(rename = $wire)]
                #[ts(rename = $wire)]
                #[strum(serialize = $wire)]
                $variant $( ( Box<$payload> ) )?,
            )*
        }

        impl TryFrom<ClientNotification> for JSONRPCNotification {
            type Error = serde_json::Error;

            fn try_from(value: ClientNotification) -> Result<Self, Self::Error> {
                match value {
                    $(
                        ClientNotification::$variant $( ( $value ) )? => Ok(Self {
                            method: $wire.to_string(),
                            params: client_notification_definitions!(@params $($value)?),
                        }),
                    )*
                }
            }
        }

        #[doc(hidden)]
        pub fn export_client_notification_schemas(
        ) -> ::anyhow::Result<Vec<RawSchemaEntry>> {
            let mut schemas = Vec::new();
            $( $(schemas.push(crate::schema_support::generate_raw_json_schema::<$payload>(stringify!($payload))?);)? )*
            Ok(schemas)
        }
    };
}

client_notification_definitions! {
    Initialized => "initialized",
    /// Optional content-free frontend measurements. Not a server clock or a
    /// claim that the server independently verified the painted revision.
    ClientOutputObserved => "diagnostics/clientOutput" (observation: v2::ClientOutputObservation),
}
