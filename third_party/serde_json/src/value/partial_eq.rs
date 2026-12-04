use super::Value;
use alloc::string::String;

fn eq_i64(value: &Value, other: i64) -> bool {
    #[cfg(not(feature = "arbitrary_precision"))]
    {
        value.as_i64() == Some(other)
    }
    #[cfg(feature = "arbitrary_precision")]
    {
        matches!(value, Value::Number(n) if n.as_str() == itoa::Buffer::new().format(other))
    }
}

fn eq_u64(value: &Value, other: u64) -> bool {
    #[cfg(not(feature = "arbitrary_precision"))]
    {
        value.as_u64() == Some(other)
    }
    #[cfg(feature = "arbitrary_precision")]
    {
        matches!(value, Value::Number(n) if n.as_str() == itoa::Buffer::new().format(other))
    }
}

fn eq_f32(value: &Value, other: f32) -> bool {
    #[cfg(not(feature = "arbitrary_precision"))]
    {
        eq_f64(value, f64::from(other))
    }
    #[cfg(feature = "arbitrary_precision")]
    {
        // Float equality does not distinguish signed zeros. Compare both
        // signs against one canonical representation to preserve transitivity.
        let other = if other == 0.0 { 0.0 } else { other };
        other.is_finite()
            && matches!(value, Value::Number(n) if n.as_str() == zmij::Buffer::new().format_finite(other))
    }
}

fn eq_f64(value: &Value, other: f64) -> bool {
    #[cfg(not(feature = "arbitrary_precision"))]
    {
        matches!(value, Value::Number(n) if super::Number::from_f64(other).as_ref() == Some(n))
    }
    #[cfg(feature = "arbitrary_precision")]
    {
        let other = if other == 0.0 { 0.0 } else { other };
        other.is_finite()
            && matches!(value, Value::Number(n) if n.as_str() == zmij::Buffer::new().format_finite(other))
    }
}

fn eq_bool(value: &Value, other: bool) -> bool {
    value.as_bool() == Some(other)
}

fn eq_str(value: &Value, other: &str) -> bool {
    value.as_str() == Some(other)
}

impl PartialEq<str> for Value {
    fn eq(&self, other: &str) -> bool {
        eq_str(self, other)
    }
}

impl PartialEq<&str> for Value {
    fn eq(&self, other: &&str) -> bool {
        eq_str(self, *other)
    }
}

impl PartialEq<Value> for str {
    fn eq(&self, other: &Value) -> bool {
        eq_str(other, self)
    }
}

impl PartialEq<Value> for &str {
    fn eq(&self, other: &Value) -> bool {
        eq_str(other, *self)
    }
}

impl PartialEq<String> for Value {
    fn eq(&self, other: &String) -> bool {
        eq_str(self, other.as_str())
    }
}

impl PartialEq<Value> for String {
    fn eq(&self, other: &Value) -> bool {
        eq_str(other, self.as_str())
    }
}

macro_rules! partialeq_numeric {
    ($($eq:ident [$($ty:ty)*])*) => {
        $($(
            impl PartialEq<$ty> for Value {
                fn eq(&self, other: &$ty) -> bool {
                    $eq(self, *other as _)
                }
            }

            impl PartialEq<Value> for $ty {
                fn eq(&self, other: &Value) -> bool {
                    $eq(other, *self as _)
                }
            }

            impl<'a> PartialEq<$ty> for &'a Value {
                fn eq(&self, other: &$ty) -> bool {
                    $eq(*self, *other as _)
                }
            }

            impl<'a> PartialEq<$ty> for &'a mut Value {
                fn eq(&self, other: &$ty) -> bool {
                    $eq(*self, *other as _)
                }
            }
        )*)*
    }
}

partialeq_numeric! {
    eq_i64[i8 i16 i32 i64 isize]
    eq_u64[u8 u16 u32 u64 usize]
    eq_f32[f32]
    eq_f64[f64]
    eq_bool[bool]
}

#[cfg(test)]
mod tests {
    use super::Value;

    #[test]
    fn primitive_float_equality_preserves_number_identity() {
        let a = Value::from(9_007_199_254_740_992u64);
        let b = Value::from(9_007_199_254_740_993u64);
        assert_ne!(a, b);
        assert_ne!(a, 9_007_199_254_740_992f64);
        assert_ne!(9_007_199_254_740_992f64, b);
        assert_ne!(Value::from(16_777_216), 16_777_216f32);
        assert_ne!(16_777_216f32, Value::from(16_777_217));
        assert_ne!(Value::from(0.1f64 + f64::EPSILON), 0.1f32);
        assert_eq!(Value::from(0.1f32), 0.1f32);
        assert_eq!(0.1f64, Value::from(0.1f64));
        assert_eq!(Value::from(42), 42);
        assert_ne!(Value::Null, f64::NAN);
        assert_ne!(f32::INFINITY, Value::Null);
        assert_eq!(Value::from(0.0f32), -0.0f32);
        assert_eq!(Value::from(0.0f64), -0.0f64);
        assert_eq!(
            Value::from(-0.0f64) == 0.0f64,
            Value::from(-0.0f64) == Value::from(0.0f64)
        );
    }
}
