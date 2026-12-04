use crate::any::value::AnyValueKind;
use crate::any::{Any, AnyTypeInfoKind};
use crate::arguments::Arguments;
use crate::encode::{Encode, IsNull};
use crate::error::BoxDynError;
use crate::types::Type;
use std::sync::Arc;

#[derive(Default)]
pub struct AnyArguments {
    #[doc(hidden)]
    pub values: AnyArgumentBuffer,
}

impl Arguments for AnyArguments {
    type Database = Any;

    fn reserve(&mut self, additional: usize, _size: usize) {
        self.values.0.reserve(additional);
    }

    fn add<'t, T>(&mut self, value: T) -> Result<(), BoxDynError>
    where
        T: Encode<'t, Self::Database> + Type<Self::Database>,
    {
        let len = self.values.0.len();
        let produced = value.produces();

        match value.encode(&mut self.values) {
            Ok(IsNull::Yes) if self.values.0.len() == len => {
                let kind = produced.unwrap_or_else(T::type_info).kind;
                self.values.0.push(AnyValueKind::Null(kind));
                Ok(())
            }
            Ok(_) if self.values.0.len() == len + 1 => Ok(()),
            Ok(_) => {
                self.values.0.truncate(len);
                Err("an Any encoder must append exactly one argument (or return NULL without appending)".into())
            }
            Err(error) => {
                self.values.0.truncate(len);
                Err(error)
            }
        }
    }

    fn len(&self) -> usize {
        self.values.0.len()
    }
}

/// The append-only buffer for encoders used with `Any`.
///
/// Encoders must not modify earlier arguments. A successful encode appends one
/// entry, or returns [`IsNull::Yes`] without appending. Any entries appended by a
/// failing encoder are discarded.
#[derive(Default)]
pub struct AnyArgumentBuffer(#[doc(hidden)] pub Vec<AnyValueKind>);

impl AnyArguments {
    #[doc(hidden)]
    pub fn convert_into<'a, A: Arguments>(self) -> Result<A, BoxDynError>
    where
        Option<i32>: Type<A::Database> + Encode<'a, A::Database>,
        Option<bool>: Type<A::Database> + Encode<'a, A::Database>,
        Option<i16>: Type<A::Database> + Encode<'a, A::Database>,
        Option<i32>: Type<A::Database> + Encode<'a, A::Database>,
        Option<i64>: Type<A::Database> + Encode<'a, A::Database>,
        Option<f32>: Type<A::Database> + Encode<'a, A::Database>,
        Option<f64>: Type<A::Database> + Encode<'a, A::Database>,
        Option<String>: Type<A::Database> + Encode<'a, A::Database>,
        Option<Vec<u8>>: Type<A::Database> + Encode<'a, A::Database>,
        bool: Type<A::Database> + Encode<'a, A::Database>,
        i16: Type<A::Database> + Encode<'a, A::Database>,
        i32: Type<A::Database> + Encode<'a, A::Database>,
        i64: Type<A::Database> + Encode<'a, A::Database>,
        f32: Type<A::Database> + Encode<'a, A::Database>,
        f64: Type<A::Database> + Encode<'a, A::Database>,
        Arc<String>: Type<A::Database> + Encode<'a, A::Database>,
        Arc<str>: Type<A::Database> + Encode<'a, A::Database>,
        Arc<Vec<u8>>: Type<A::Database> + Encode<'a, A::Database>,
    {
        let mut out = A::default();

        for arg in self.values.0 {
            match arg {
                AnyValueKind::Null(AnyTypeInfoKind::Null) => out.add(Option::<i32>::None),
                AnyValueKind::Null(AnyTypeInfoKind::Bool) => out.add(Option::<bool>::None),
                AnyValueKind::Null(AnyTypeInfoKind::SmallInt) => out.add(Option::<i16>::None),
                AnyValueKind::Null(AnyTypeInfoKind::Integer) => out.add(Option::<i32>::None),
                AnyValueKind::Null(AnyTypeInfoKind::BigInt) => out.add(Option::<i64>::None),
                AnyValueKind::Null(AnyTypeInfoKind::Real) => out.add(Option::<f32>::None),
                AnyValueKind::Null(AnyTypeInfoKind::Double) => out.add(Option::<f64>::None),
                AnyValueKind::Null(AnyTypeInfoKind::Text) => out.add(Option::<String>::None),
                AnyValueKind::Null(AnyTypeInfoKind::Blob) => out.add(Option::<Vec<u8>>::None),
                AnyValueKind::Bool(b) => out.add(b),
                AnyValueKind::SmallInt(i) => out.add(i),
                AnyValueKind::Integer(i) => out.add(i),
                AnyValueKind::BigInt(i) => out.add(i),
                AnyValueKind::Real(r) => out.add(r),
                AnyValueKind::Double(d) => out.add(d),
                AnyValueKind::Text(t) => out.add(t),
                AnyValueKind::TextSlice(t) => out.add(t),
                AnyValueKind::Blob(b) => out.add(b),
            }?
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::any::AnyTypeInfo;

    enum TestValue {
        Null(Option<AnyTypeInfoKind>),
        ExplicitNull,
        Fails,
        Missing,
        Multiple,
    }

    impl Type<Any> for TestValue {
        fn type_info() -> AnyTypeInfo {
            AnyTypeInfo {
                kind: AnyTypeInfoKind::Text,
            }
        }
    }

    impl Encode<'_, Any> for TestValue {
        fn produces(&self) -> Option<AnyTypeInfo> {
            match self {
                Self::Null(Some(kind)) => Some(AnyTypeInfo { kind: *kind }),
                _ => None,
            }
        }

        fn encode_by_ref(&self, buf: &mut AnyArgumentBuffer) -> Result<IsNull, BoxDynError> {
            match self {
                Self::Null(_) => Ok(IsNull::Yes),
                Self::ExplicitNull => {
                    buf.0.push(AnyValueKind::Null(AnyTypeInfoKind::Blob));
                    Ok(IsNull::Yes)
                }
                Self::Fails => {
                    buf.0
                        .extend([AnyValueKind::Integer(99), AnyValueKind::Bool(true)]);
                    Err("test encoding error".into())
                }
                Self::Missing => Ok(IsNull::No),
                Self::Multiple => {
                    buf.0
                        .extend([AnyValueKind::Integer(99), AnyValueKind::Bool(true)]);
                    Ok(IsNull::No)
                }
            }
        }
    }

    #[test]
    fn null_encoders_add_one_slot_and_preserve_type_and_order() {
        use AnyTypeInfoKind as Kind;

        let mut args = AnyArguments::default();
        args.add(TestValue::Null(None)).unwrap();
        args.add(Some(TestValue::Null(Some(Kind::Double)))).unwrap();
        args.add(TestValue::ExplicitNull).unwrap();
        args.add(None::<i64>).unwrap();
        args.add(Some(42_i32)).unwrap();
        args.add(true).unwrap();
        assert!(matches!(
            args.values.0.as_slice(),
            [
                AnyValueKind::Null(Kind::Text),
                AnyValueKind::Null(Kind::Double),
                AnyValueKind::Null(Kind::Blob),
                AnyValueKind::Null(Kind::BigInt),
                AnyValueKind::Integer(42),
                AnyValueKind::Bool(true),
            ]
        ));
    }

    #[test]
    fn unsuccessful_encoders_leave_existing_arguments_unchanged() {
        let mut args = AnyArguments::default();
        args.add(1_i32).unwrap();
        assert_eq!(
            args.add(TestValue::Fails).unwrap_err().to_string(),
            "test encoding error"
        );
        assert!(args.add(TestValue::Missing).is_err());
        assert!(args.add(TestValue::Multiple).is_err());
        assert_eq!(args.len(), 1);
        args.add(2_i32).unwrap();
        assert!(matches!(
            args.values.0.as_slice(),
            [AnyValueKind::Integer(1), AnyValueKind::Integer(2)]
        ));
    }
}
