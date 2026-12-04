use crate::any::{Any, AnyTypeInfo, AnyTypeInfoKind};
use crate::database::Database;
use crate::error::BoxDynError;
use crate::types::Type;
use crate::value::{Value, ValueRef};
use std::borrow::Cow;
use std::sync::Arc;

#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum AnyValueKind {
    Null(AnyTypeInfoKind),
    Bool(bool),
    SmallInt(i16),
    Integer(i32),
    BigInt(i64),
    Real(f32),
    Double(f64),
    Text(Arc<String>),
    TextSlice(Arc<str>),
    Blob(Arc<Vec<u8>>),
}

impl AnyValueKind {
    fn type_info(&self) -> AnyTypeInfo {
        AnyTypeInfo {
            kind: match self {
                AnyValueKind::Null(kind) => *kind,
                AnyValueKind::Bool(_) => AnyTypeInfoKind::Bool,
                AnyValueKind::SmallInt(_) => AnyTypeInfoKind::SmallInt,
                AnyValueKind::Integer(_) => AnyTypeInfoKind::Integer,
                AnyValueKind::BigInt(_) => AnyTypeInfoKind::BigInt,
                AnyValueKind::Real(_) => AnyTypeInfoKind::Real,
                AnyValueKind::Double(_) => AnyTypeInfoKind::Double,
                AnyValueKind::Text(_) => AnyTypeInfoKind::Text,
                AnyValueKind::TextSlice(_) => AnyTypeInfoKind::Text,
                AnyValueKind::Blob(_) => AnyTypeInfoKind::Blob,
            },
        }
    }

    pub(in crate::any) fn unexpected<Expected: Type<Any>>(&self) -> Result<Expected, BoxDynError> {
        let expected = Expected::type_info();
        let actual = self.type_info();
        let error = match self {
            AnyValueKind::Null(kind) if *kind != AnyTypeInfoKind::Null => {
                format!("expected {expected}, got NULL of type {actual}")
            }
            _ => format!("expected {expected}, got {actual}"),
        };

        Err(error.into())
    }

    pub(in crate::any) fn try_integer<T>(&self) -> Result<T, BoxDynError>
    where
        T: Type<Any> + TryFrom<i16> + TryFrom<i32> + TryFrom<i64>,
        BoxDynError: From<<T as TryFrom<i16>>::Error>,
        BoxDynError: From<<T as TryFrom<i32>>::Error>,
        BoxDynError: From<<T as TryFrom<i64>>::Error>,
    {
        Ok(match self {
            AnyValueKind::SmallInt(i) => (*i).try_into()?,
            AnyValueKind::Integer(i) => (*i).try_into()?,
            AnyValueKind::BigInt(i) => (*i).try_into()?,
            _ => return self.unexpected(),
        })
    }
}

#[derive(Clone, Debug)]
pub struct AnyValue {
    #[doc(hidden)]
    pub kind: AnyValueKind,
}

#[derive(Clone, Debug)]
pub struct AnyValueRef<'a> {
    pub(crate) kind: &'a AnyValueKind,
}

impl Value for AnyValue {
    type Database = Any;

    fn as_ref(&self) -> <Self::Database as Database>::ValueRef<'_> {
        AnyValueRef { kind: &self.kind }
    }

    fn type_info(&self) -> Cow<'_, <Self::Database as Database>::TypeInfo> {
        Cow::Owned(self.kind.type_info())
    }

    fn is_null(&self) -> bool {
        matches!(self.kind, AnyValueKind::Null(_))
    }
}

impl<'a> ValueRef<'a> for AnyValueRef<'a> {
    type Database = Any;

    fn to_owned(&self) -> <Self::Database as Database>::Value {
        AnyValue {
            kind: self.kind.clone(),
        }
    }

    fn type_info(&self) -> Cow<'_, <Self::Database as Database>::TypeInfo> {
        Cow::Owned(self.kind.type_info())
    }

    fn is_null(&self) -> bool {
        matches!(self.kind, AnyValueKind::Null(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::Decode;

    #[test]
    fn typed_null_metadata_does_not_change_nullness() {
        for kind in [
            AnyTypeInfoKind::Text,
            AnyTypeInfoKind::BigInt,
            AnyTypeInfoKind::Null,
        ] {
            let value = AnyValue {
                kind: AnyValueKind::Null(kind),
            };
            let borrowed = value.as_ref();
            assert_eq!(value.type_info().kind(), kind);
            assert_eq!(borrowed.type_info().kind(), kind);
            assert_eq!(ValueRef::to_owned(&borrowed).type_info().kind(), kind);
            assert!(value.is_null());
            assert!(borrowed.is_null());
            assert_eq!(value.try_decode::<Option<String>>().unwrap(), None);
        }
    }

    #[test]
    fn unexpected_value_errors_do_not_include_payloads() {
        let text = AnyValue {
            kind: AnyValueKind::Text(Arc::new("dummy payload ".repeat(4096))),
        };
        let error = <Vec<u8> as Decode<Any>>::decode(text.as_ref()).unwrap_err();
        assert_eq!(error.to_string(), "expected BLOB, got TEXT");

        let blob = AnyValue {
            kind: AnyValueKind::Blob(Arc::new(vec![219; 65536])),
        };
        let error = <i32 as Decode<Any>>::decode(blob.as_ref()).unwrap_err();
        assert_eq!(error.to_string(), "expected INTEGER, got BLOB");

        let null = AnyValue {
            kind: AnyValueKind::Null(AnyTypeInfoKind::Blob),
        };
        let error = <Vec<u8> as Decode<Any>>::decode(null.as_ref()).unwrap_err();
        assert_eq!(error.to_string(), "expected BLOB, got NULL of type BLOB");
    }
}
