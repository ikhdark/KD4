use crate::any::{Any, AnyArgumentBuffer, AnyTypeInfo, AnyTypeInfoKind, AnyValueKind, AnyValueRef};
use crate::database::Database;
use crate::decode::Decode;
use crate::encode::{Encode, IsNull};
use crate::error::BoxDynError;
use crate::types::Type;

impl Type<Any> for f32 {
    fn type_info() -> AnyTypeInfo {
        AnyTypeInfo {
            kind: AnyTypeInfoKind::Real,
        }
    }
}

impl Encode<'_, Any> for f32 {
    fn encode_by_ref(&self, buf: &mut AnyArgumentBuffer) -> Result<IsNull, BoxDynError> {
        buf.0.push(AnyValueKind::Real(*self));
        Ok(IsNull::No)
    }
}

impl<'r> Decode<'r, Any> for f32 {
    fn decode(value: AnyValueRef<'r>) -> Result<Self, BoxDynError> {
        match value.kind {
            AnyValueKind::Real(r) => Ok(*r),
            other => other.unexpected(),
        }
    }
}

impl Type<Any> for f64 {
    fn type_info() -> AnyTypeInfo {
        AnyTypeInfo {
            kind: AnyTypeInfoKind::Double,
        }
    }

    fn compatible(ty: &AnyTypeInfo) -> bool {
        matches!(ty.kind(), AnyTypeInfoKind::Real | AnyTypeInfoKind::Double)
    }
}

impl Encode<'_, Any> for f64 {
    fn encode_by_ref(
        &self,
        buf: &mut <Any as Database>::ArgumentBuffer,
    ) -> Result<IsNull, BoxDynError> {
        buf.0.push(AnyValueKind::Double(*self));
        Ok(IsNull::No)
    }
}

impl<'r> Decode<'r, Any> for f64 {
    fn decode(value: <Any as Database>::ValueRef<'r>) -> Result<Self, BoxDynError> {
        match value.kind {
            // Widening is safe
            AnyValueKind::Real(r) => Ok(*r as f64),
            AnyValueKind::Double(d) => Ok(*d),
            other => other.unexpected(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::any::{AnyColumn, AnyRow, AnyTypeInfo, AnyTypeInfoKind, AnyValue, AnyValueKind};
    use crate::row::Row;
    use crate::value::Value;

    fn row(kind: AnyTypeInfoKind, value: AnyValueKind) -> AnyRow {
        AnyRow {
            column_names: Default::default(),
            columns: vec![AnyColumn {
                ordinal: 0,
                name: "value".into(),
                type_info: AnyTypeInfo { kind },
            }],
            values: vec![AnyValue { kind: value }],
        }
    }

    #[test]
    fn checked_float_reads_match_supported_decodes() {
        let real = row(AnyTypeInfoKind::Real, AnyValueKind::Real(1.5));
        assert_eq!(real.try_get::<f32, _>(0).unwrap(), 1.5);
        assert_eq!(real.try_get::<f64, _>(0).unwrap(), 1.5);
        assert_eq!(real.try_get::<Option<f64>, _>(0).unwrap(), Some(1.5));
        assert_eq!(real.values[0].try_decode::<f64>().unwrap(), 1.5);

        let double = row(AnyTypeInfoKind::Double, AnyValueKind::Double(2.25));
        assert_eq!(double.try_get::<f64, _>(0).unwrap(), 2.25);
        assert!(double.try_get::<f32, _>(0).is_err());

        let null = row(
            AnyTypeInfoKind::Real,
            AnyValueKind::Null(AnyTypeInfoKind::Real),
        );
        assert_eq!(null.try_get::<Option<f64>, _>(0).unwrap(), None);
        assert!(null.try_get::<f64, _>(0).is_err());

        let integer = row(AnyTypeInfoKind::Integer, AnyValueKind::Integer(1));
        assert!(integer.try_get::<f64, _>(0).is_err());
    }
}
