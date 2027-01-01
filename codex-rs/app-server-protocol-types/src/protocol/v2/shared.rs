//! The macro that mirrors a core enum on the wire.

// Mirror a unit enum while preserving each API's wire names and trait surface.
// Output-only projections must not imply a supported reverse conversion.
macro_rules! v2_enum_from_core {
    (
        project;
        $(#[$enum_meta:meta])*
        pub enum $Name:ident from $Src:path {
            $( $(#[$variant_meta:meta])* $Variant:ident ),+ $(,)?
        }
    ) => {
        $(#[$enum_meta])*
        pub enum $Name {
            $( $(#[$variant_meta])* $Variant ),+
        }

        impl From<$Src> for $Name {
            fn from(value: $Src) -> Self {
                match value { $( <$Src>::$Variant => $Name::$Variant ),+ }
            }
        }
    };
    (
        rename_all = $rename_all:literal;
        $(export_to = $export_to:literal;)?
        $(#[$enum_meta:meta])*
        pub enum $Name:ident from $Src:path { $($variants:tt)* }
    ) => {
        v2_enum_from_core! {
            mirror;
            $(#[$enum_meta])*
            #[serde(rename_all = $rename_all)]
            #[ts(rename_all = $rename_all)]
            $(#[ts(export_to = $export_to)])?
            pub enum $Name from $Src { $($variants)* }
        }

        impl From<$Name> for $Src {
            fn from(value: $Name) -> Self {
                value.to_core()
            }
        }
    };
    (
        mirror;
        $(#[$enum_meta:meta])*
        pub enum $Name:ident from $Src:path {
            $( $(#[$variant_meta:meta])* $Variant:ident ),+ $(,)?
        }
    ) => {
        v2_enum_from_core! {
            project;
            #[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
            $(#[$enum_meta])*
            pub enum $Name from $Src { $( $(#[$variant_meta])* $Variant ),+ }
        }

        impl $Name {
            pub fn to_core(self) -> $Src {
                match self { $( $Name::$Variant => <$Src>::$Variant ),+ }
            }
        }
    };
    (
        $(#[$enum_meta:meta])*
        pub enum $Name:ident from $Src:path { $($variants:tt)* }
    ) => {
        v2_enum_from_core! {
            mirror;
            $(#[$enum_meta])*
            #[serde(rename_all = "camelCase")]
            #[ts(export_to = "v2/")]
            pub enum $Name from $Src { $($variants)* }
        }
    };
}

pub(super) use v2_enum_from_core;
pub use crate::protocol::v2::approval_policy::ApprovalsReviewer;
pub use crate::protocol::v2::approval_policy::AskForApproval;
pub use crate::protocol::v2::error_info::CodexErrorInfo;
pub use crate::protocol::v2::error_info::NonSteerableTurnKind;
pub use crate::protocol::v2::error_info::ReplayDisposition;
pub use crate::protocol::v2::client_sandbox::SandboxMode;
