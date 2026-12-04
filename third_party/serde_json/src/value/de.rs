use crate::de::cautious_capacity;
use crate::error::{Error, ErrorCode};
use crate::map::Map;
use crate::number::Number;
use crate::value::{Value, VALUE_CONVERSION_DEPTH};
use alloc::borrow::{Cow, ToOwned};
use alloc::string::String;
#[cfg(feature = "raw_value")]
use alloc::string::ToString;
use alloc::vec::{self, Vec};
use core::fmt;
use core::slice;
use core::str::FromStr;
use serde::de::{
    self, Deserialize, DeserializeSeed, Deserializer as _, EnumAccess, Expected, IntoDeserializer,
    MapAccess, SeqAccess, Unexpected, VariantAccess, Visitor,
};
use serde::forward_to_deserialize_any;

#[cfg(feature = "arbitrary_precision")]
use crate::number::NumberFromString;

impl<'de> Deserialize<'de> for Value {
    #[inline]
    fn deserialize<D>(deserializer: D) -> Result<Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ValueVisitor;

        impl<'de> Visitor<'de> for ValueVisitor {
            type Value = Value;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("any valid JSON value")
            }

            #[inline]
            fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
                Ok(Value::Bool(value))
            }

            #[inline]
            fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
                Ok(Value::Number(value.into()))
            }

            fn visit_i128<E>(self, value: i128) -> Result<Value, E>
            where
                E: serde::de::Error,
            {
                let de = serde::de::value::I128Deserializer::new(value);
                Number::deserialize(de).map(Value::Number)
            }

            #[inline]
            fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
                Ok(Value::Number(value.into()))
            }

            fn visit_u128<E>(self, value: u128) -> Result<Value, E>
            where
                E: serde::de::Error,
            {
                let de = serde::de::value::U128Deserializer::new(value);
                Number::deserialize(de).map(Value::Number)
            }

            #[inline]
            fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
                Ok(Number::from_f64(value).map_or(Value::Null, Value::Number))
            }

            #[cfg(any(feature = "std", feature = "alloc"))]
            #[inline]
            fn visit_str<E>(self, value: &str) -> Result<Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_string(String::from(value))
            }

            #[cfg(any(feature = "std", feature = "alloc"))]
            #[inline]
            fn visit_string<E>(self, value: String) -> Result<Value, E> {
                Ok(Value::String(value))
            }

            #[inline]
            fn visit_none<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }

            #[inline]
            fn visit_some<D>(self, deserializer: D) -> Result<Value, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                Deserialize::deserialize(deserializer)
            }

            #[inline]
            fn visit_unit<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }

            #[inline]
            fn visit_seq<V>(self, mut visitor: V) -> Result<Value, V::Error>
            where
                V: SeqAccess<'de>,
            {
                let mut vec = Vec::with_capacity(cautious_capacity::<Value>(
                    visitor.size_hint().unwrap_or(0),
                ));

                while let Some(elem) = tri!(visitor.next_element()) {
                    vec.push(elem);
                }

                Ok(Value::Array(vec))
            }

            #[cfg(any(feature = "std", feature = "alloc"))]
            fn visit_map<V>(self, mut visitor: V) -> Result<Value, V::Error>
            where
                V: MapAccess<'de>,
            {
                match tri!(visitor.next_key_seed(KeyClassifier)) {
                    #[cfg(feature = "arbitrary_precision")]
                    Some(KeyClass::Number) => {
                        let number: NumberFromString = tri!(visitor.next_value());
                        Ok(Value::Number(number.value))
                    }
                    #[cfg(feature = "raw_value")]
                    Some(KeyClass::RawValue) => {
                        let value = tri!(visitor.next_value_seed(crate::raw::BoxedFromString));
                        crate::from_str(value.get()).map_err(de::Error::custom)
                    }
                    Some(KeyClass::Map(first_key)) => {
                        let mut values = Map::with_capacity_hint(visitor.size_hint(), 1);

                        values.insert(first_key, tri!(visitor.next_value()));
                        while let Some((key, value)) = tri!(visitor.next_entry()) {
                            values.insert(key, value);
                        }

                        Ok(Value::Object(values))
                    }
                    None => Ok(Value::Object(Map::new())),
                }
            }
        }

        deserializer.deserialize_any(ValueVisitor)
    }
}

impl FromStr for Value {
    type Err = Error;
    fn from_str(s: &str) -> Result<Value, Error> {
        crate::from_str(s)
    }
}

impl FromStr for Map<String, Value> {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Error> {
        crate::from_str(s)
    }
}

macro_rules! deserialize_number {
    ($method:ident) => {
        #[cfg(not(feature = "arbitrary_precision"))]
        fn $method<V>(self, visitor: V) -> Result<V::Value, Error>
        where
            V: Visitor<'de>,
        {
            match self {
                Value::Number(n) => n.deserialize_any(visitor),
                _ => Err(self.invalid_type(&visitor)),
            }
        }

        #[cfg(feature = "arbitrary_precision")]
        fn $method<V>(self, visitor: V) -> Result<V::Value, Error>
        where
            V: Visitor<'de>,
        {
            match self {
                Value::Number(n) => n.$method(visitor),
                _ => self.deserialize_any(visitor),
            }
        }
    };
}

fn visit_array<'de, V>(array: Vec<Value>, visitor: V) -> Result<V::Value, Error>
where
    V: Visitor<'de>,
{
    let len = array.len();
    let mut deserializer = SeqDeserializer::new(array);
    let seq = tri!(visitor.visit_seq(&mut deserializer));
    let remaining = deserializer.iter.len();
    if remaining == 0 {
        Ok(seq)
    } else {
        Err(serde::de::Error::invalid_length(
            len,
            &"fewer elements in array",
        ))
    }
}

impl<'de> serde::Deserializer<'de> for Map<String, Value> {
    type Error = Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let len = self.len();
        let mut deserializer = MapDeserializer::new(self);
        let map = tri!(visitor.visit_map(&mut deserializer));
        let remaining = deserializer.iter.len();
        if remaining == 0 {
            Ok(map)
        } else {
            Err(serde::de::Error::invalid_length(
                len,
                &"fewer elements in map",
            ))
        }
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let mut iter = self.into_iter();
        let (variant, value) = match iter.next() {
            Some(v) => v,
            None => {
                return Err(serde::de::Error::invalid_value(
                    Unexpected::Map,
                    &"map with a single key",
                ));
            }
        };
        // enums are encoded in json as maps with a single key:value pair
        if iter.next().is_some() {
            return Err(serde::de::Error::invalid_value(
                Unexpected::Map,
                &"map with a single key",
            ));
        }

        visitor.visit_enum(EnumDeserializer {
            variant,
            value: Some(value),
        })
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        #[cfg(feature = "raw_value")]
        if name == crate::raw::TOKEN {
            return visitor.visit_map(crate::raw::OwnedRawDeserializer {
                raw_value: Some(tri!(crate::to_string(&self))),
            });
        }

        let _ = name;
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        drop(self);
        visitor.visit_unit()
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple
        tuple_struct map struct identifier
    }
}

impl<'de> serde::Deserializer<'de> for Value {
    type Error = Error;

    #[inline]
    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self {
            Value::Null => visitor.visit_unit(),
            Value::Bool(v) => visitor.visit_bool(v),
            Value::Number(n) => n.deserialize_any(visitor),
            #[cfg(any(feature = "std", feature = "alloc"))]
            Value::String(v) => visitor.visit_string(v),
            #[cfg(not(any(feature = "std", feature = "alloc")))]
            Value::String(_) => unreachable!(),
            Value::Array(v) => visit_array(v, visitor),
            Value::Object(v) => v.deserialize_any(visitor),
        }
    }

    deserialize_number!(deserialize_i8);
    deserialize_number!(deserialize_i16);
    deserialize_number!(deserialize_i32);
    deserialize_number!(deserialize_i64);
    deserialize_number!(deserialize_i128);
    deserialize_number!(deserialize_u8);
    deserialize_number!(deserialize_u16);
    deserialize_number!(deserialize_u32);
    deserialize_number!(deserialize_u64);
    deserialize_number!(deserialize_u128);
    deserialize_number!(deserialize_f32);
    deserialize_number!(deserialize_f64);

    #[inline]
    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self {
            Value::Null => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    #[inline]
    fn deserialize_enum<V>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self {
            Value::Object(value) => value.deserialize_enum(name, variants, visitor),
            Value::String(variant) => visitor.visit_enum(EnumDeserializer {
                variant,
                value: None,
            }),
            other => Err(serde::de::Error::invalid_type(
                other.unexpected(),
                &"string or map",
            )),
        }
    }

    #[inline]
    fn deserialize_newtype_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        #[cfg(feature = "raw_value")]
        {
            if name == crate::raw::TOKEN {
                return visitor.visit_map(crate::raw::OwnedRawDeserializer {
                    raw_value: Some(self.to_string()),
                });
            }
        }

        let _ = name;
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self {
            Value::Bool(v) => visitor.visit_bool(v),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_char<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_string(visitor)
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_string(visitor)
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self {
            #[cfg(any(feature = "std", feature = "alloc"))]
            Value::String(v) => visitor.visit_string(v),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_byte_buf(visitor)
    }

    fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self {
            #[cfg(any(feature = "std", feature = "alloc"))]
            Value::String(v) => visitor.visit_string(v),
            Value::Array(v) => visit_array(v, visitor),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self {
            Value::Null => visitor.visit_unit(),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_unit_struct<V>(self, _name: &'static str, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_unit(visitor)
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self {
            Value::Array(v) => visit_array(v, visitor),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_tuple<V>(self, _len: usize, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }

    fn deserialize_map<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self {
            Value::Object(v) => v.deserialize_any(visitor),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self {
            Value::Array(v) => visit_array(v, visitor),
            Value::Object(v) => v.deserialize_any(visitor),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_string(visitor)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        drop(self);
        visitor.visit_unit()
    }
}

struct EnumDeserializer {
    variant: String,
    value: Option<Value>,
}

impl<'de> EnumAccess<'de> for EnumDeserializer {
    type Error = Error;
    type Variant = VariantDeserializer;

    fn variant_seed<V>(self, seed: V) -> Result<(V::Value, VariantDeserializer), Error>
    where
        V: DeserializeSeed<'de>,
    {
        let variant = self.variant.into_deserializer();
        let visitor = VariantDeserializer { value: self.value };
        seed.deserialize(variant).map(|v| (v, visitor))
    }
}

impl<'de> IntoDeserializer<'de, Error> for Value {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self::Deserializer {
        self
    }
}

impl<'de> IntoDeserializer<'de, Error> for &'de Value {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self::Deserializer {
        self
    }
}

struct VariantDeserializer {
    value: Option<Value>,
}

impl<'de> VariantAccess<'de> for VariantDeserializer {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        match self.value {
            Some(value) => Deserialize::deserialize(value),
            None => Ok(()),
        }
    }

    fn newtype_variant_seed<T>(self, seed: T) -> Result<T::Value, Error>
    where
        T: DeserializeSeed<'de>,
    {
        match self.value {
            Some(value) => seed.deserialize(value),
            None => Err(serde::de::Error::invalid_type(
                Unexpected::UnitVariant,
                &"newtype variant",
            )),
        }
    }

    fn tuple_variant<V>(self, _len: usize, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Some(Value::Array(v)) => visit_array(v, visitor),
            Some(other) => Err(serde::de::Error::invalid_type(
                other.unexpected(),
                &"tuple variant",
            )),
            None => Err(serde::de::Error::invalid_type(
                Unexpected::UnitVariant,
                &"tuple variant",
            )),
        }
    }

    fn struct_variant<V>(
        self,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Some(Value::Object(v)) => v.deserialize_any(visitor),
            Some(Value::Array(v)) => visit_array(v, visitor),
            Some(other) => Err(serde::de::Error::invalid_type(
                other.unexpected(),
                &"struct variant",
            )),
            None => Err(serde::de::Error::invalid_type(
                Unexpected::UnitVariant,
                &"struct variant",
            )),
        }
    }
}

struct SeqDeserializer {
    iter: vec::IntoIter<Value>,
}

impl SeqDeserializer {
    fn new(vec: Vec<Value>) -> Self {
        SeqDeserializer {
            iter: vec.into_iter(),
        }
    }
}

impl<'de> SeqAccess<'de> for SeqDeserializer {
    type Error = Error;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Error>
    where
        T: DeserializeSeed<'de>,
    {
        match self.iter.next() {
            Some(value) => seed.deserialize(value).map(Some),
            None => Ok(None),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        match self.iter.size_hint() {
            (lower, Some(upper)) if lower == upper => Some(upper),
            _ => None,
        }
    }
}

struct MapDeserializer {
    iter: <Map<String, Value> as IntoIterator>::IntoIter,
    value: Option<Value>,
}

impl MapDeserializer {
    fn new(map: Map<String, Value>) -> Self {
        MapDeserializer {
            iter: map.into_iter(),
            value: None,
        }
    }
}

impl<'de> MapAccess<'de> for MapDeserializer {
    type Error = Error;

    fn next_key_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Error>
    where
        T: DeserializeSeed<'de>,
    {
        match self.iter.next() {
            Some((key, value)) => {
                self.value = Some(value);
                let key_de = MapKeyDeserializer {
                    key: Cow::Owned(key),
                };
                seed.deserialize(key_de).map(Some)
            }
            None => Ok(None),
        }
    }

    fn next_value_seed<T>(&mut self, seed: T) -> Result<T::Value, Error>
    where
        T: DeserializeSeed<'de>,
    {
        match self.value.take() {
            Some(value) => seed.deserialize(value),
            None => Err(serde::de::Error::custom("value is missing")),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        match self.iter.size_hint() {
            (lower, Some(upper)) if lower == upper => Some(upper),
            _ => None,
        }
    }
}

macro_rules! deserialize_value_ref_number {
    ($method:ident) => {
        #[cfg(not(feature = "arbitrary_precision"))]
        fn $method<V>(self, visitor: V) -> Result<V::Value, Error>
        where
            V: Visitor<'de>,
        {
            match self.0 {
                Value::Number(n) => n.deserialize_any(visitor),
                _ => Err(self.invalid_type(&visitor)),
            }
        }

        #[cfg(feature = "arbitrary_precision")]
        fn $method<V>(self, visitor: V) -> Result<V::Value, Error>
        where
            V: Visitor<'de>,
        {
            match self.0 {
                Value::Number(n) => n.$method(visitor),
                _ => self.deserialize_any(visitor),
            }
        }
    };
}

fn visit_array_ref<'de, V>(array: &'de [Value], visitor: V, depth: u8) -> Result<V::Value, Error>
where
    V: Visitor<'de>,
{
    let len = array.len();
    let mut deserializer = SeqRefDeserializer::new(array, tri!(child_depth(depth)));
    let seq = tri!(visitor.visit_seq(&mut deserializer));
    let remaining = deserializer.iter.len();
    if remaining == 0 {
        Ok(seq)
    } else {
        Err(serde::de::Error::invalid_length(
            len,
            &"fewer elements in array",
        ))
    }
}

impl<'de> serde::Deserializer<'de> for &'de Map<String, Value> {
    type Error = Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visit_map_ref(self, visitor, VALUE_CONVERSION_DEPTH)
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visit_enum_ref(self, visitor, VALUE_CONVERSION_DEPTH)
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        #[cfg(feature = "raw_value")]
        if name == crate::raw::TOKEN {
            return visitor.visit_map(crate::raw::OwnedRawDeserializer {
                raw_value: Some(tri!(crate::to_string(self))),
            });
        }

        let _ = name;
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple
        tuple_struct map struct identifier
    }
}

fn child_depth(depth: u8) -> Result<u8, Error> {
    depth
        .checked_sub(1)
        .ok_or_else(|| Error::syntax(ErrorCode::RecursionLimitExceeded, 0, 0))
}

fn visit_map_ref<'de, V>(
    map: &'de Map<String, Value>,
    visitor: V,
    depth: u8,
) -> Result<V::Value, Error>
where
    V: Visitor<'de>,
{
    let len = map.len();
    let mut deserializer = MapRefDeserializer::new(map, tri!(child_depth(depth)));
    let map = tri!(visitor.visit_map(&mut deserializer));
    if deserializer.iter.len() == 0 {
        Ok(map)
    } else {
        Err(serde::de::Error::invalid_length(
            len,
            &"fewer elements in map",
        ))
    }
}

fn visit_enum_ref<'de, V>(
    map: &'de Map<String, Value>,
    visitor: V,
    depth: u8,
) -> Result<V::Value, Error>
where
    V: Visitor<'de>,
{
    let mut iter = map.iter();
    let (variant, value) = match iter.next() {
        Some(pair) if iter.next().is_none() => pair,
        _ => {
            return Err(de::Error::invalid_value(
                Unexpected::Map,
                &"map with a single key",
            ))
        }
    };
    visitor.visit_enum(EnumRefDeserializer {
        variant,
        value: Some(value),
        depth: tri!(child_depth(depth)),
    })
}

#[derive(Clone, Copy)]
struct ValueRef<'de>(&'de Value, u8);

impl<'de> ValueRef<'de> {
    fn invalid_type(self, expected: &dyn Expected) -> Error {
        self.0.invalid_type(expected)
    }

    fn descend(self) -> Result<Self, Error> {
        Ok(Self(self.0, tri!(child_depth(self.1))))
    }
}

macro_rules! forward_value_ref {
    ($method:ident $(, $arg:ident: $ty:ty)*) => {
        fn $method<V>(self, $($arg: $ty,)* visitor: V) -> Result<V::Value, Error>
        where
            V: Visitor<'de>,
        {
            ValueRef(self, VALUE_CONVERSION_DEPTH).$method($($arg,)* visitor)
        }
    };
}

impl<'de> serde::Deserializer<'de> for &'de Value {
    type Error = Error;

    forward_value_ref!(deserialize_i8);
    forward_value_ref!(deserialize_i16);
    forward_value_ref!(deserialize_i32);
    forward_value_ref!(deserialize_i64);
    forward_value_ref!(deserialize_i128);
    forward_value_ref!(deserialize_u8);
    forward_value_ref!(deserialize_u16);
    forward_value_ref!(deserialize_u32);
    forward_value_ref!(deserialize_u64);
    forward_value_ref!(deserialize_u128);
    forward_value_ref!(deserialize_f32);
    forward_value_ref!(deserialize_f64);
    forward_value_ref!(deserialize_any);
    forward_value_ref!(deserialize_option);
    forward_value_ref!(deserialize_enum, name: &'static str, variants: &'static [&'static str]);
    forward_value_ref!(deserialize_newtype_struct, name: &'static str);
    forward_value_ref!(deserialize_bool);
    forward_value_ref!(deserialize_char);
    forward_value_ref!(deserialize_str);
    forward_value_ref!(deserialize_string);
    forward_value_ref!(deserialize_bytes);
    forward_value_ref!(deserialize_byte_buf);
    forward_value_ref!(deserialize_unit);
    forward_value_ref!(deserialize_unit_struct, _name: &'static str);
    forward_value_ref!(deserialize_seq);
    forward_value_ref!(deserialize_tuple, _len: usize);
    forward_value_ref!(deserialize_tuple_struct, _name: &'static str, _len: usize);
    forward_value_ref!(deserialize_map);
    forward_value_ref!(deserialize_struct, _name: &'static str, _fields: &'static [&'static str]);
    forward_value_ref!(deserialize_identifier);
    forward_value_ref!(deserialize_ignored_any);
}

impl<'de> serde::Deserializer<'de> for ValueRef<'de> {
    type Error = Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            Value::Null => visitor.visit_unit(),
            Value::Bool(v) => visitor.visit_bool(*v),
            Value::Number(n) => n.deserialize_any(visitor),
            Value::String(v) => visitor.visit_borrowed_str(v),
            Value::Array(v) => visit_array_ref(v, visitor, self.1),
            Value::Object(v) => visit_map_ref(v, visitor, self.1),
        }
    }

    deserialize_value_ref_number!(deserialize_i8);
    deserialize_value_ref_number!(deserialize_i16);
    deserialize_value_ref_number!(deserialize_i32);
    deserialize_value_ref_number!(deserialize_i64);
    #[cfg(not(feature = "arbitrary_precision"))]
    deserialize_value_ref_number!(deserialize_i128);

    #[cfg(feature = "arbitrary_precision")]
    fn deserialize_i128<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            Value::Number(n) => n.deserialize_i128(visitor),
            _ => self.deserialize_any(visitor),
        }
    }
    deserialize_value_ref_number!(deserialize_u8);
    deserialize_value_ref_number!(deserialize_u16);
    deserialize_value_ref_number!(deserialize_u32);
    deserialize_value_ref_number!(deserialize_u64);
    #[cfg(not(feature = "arbitrary_precision"))]
    deserialize_value_ref_number!(deserialize_u128);

    #[cfg(feature = "arbitrary_precision")]
    fn deserialize_u128<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            Value::Number(n) => n.deserialize_u128(visitor),
            _ => self.deserialize_any(visitor),
        }
    }
    deserialize_value_ref_number!(deserialize_f32);
    deserialize_value_ref_number!(deserialize_f64);

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match *self.0 {
            Value::Null => visitor.visit_none(),
            _ => visitor.visit_some(tri!(self.descend())),
        }
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            Value::Object(value) => visit_enum_ref(value, visitor, self.1),
            Value::String(variant) => visitor.visit_enum(EnumRefDeserializer {
                variant,
                value: None,
                depth: self.1,
            }),
            other => Err(serde::de::Error::invalid_type(
                other.unexpected(),
                &"string or map",
            )),
        }
    }

    #[inline]
    fn deserialize_newtype_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        #[cfg(feature = "raw_value")]
        {
            if name == crate::raw::TOKEN {
                return visitor.visit_map(crate::raw::OwnedRawDeserializer {
                    raw_value: Some(tri!(crate::to_string(self.0))),
                });
            }
        }

        let _ = name;
        visitor.visit_newtype_struct(tri!(self.descend()))
    }

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match *self.0 {
            Value::Bool(v) => visitor.visit_bool(v),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_char<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_str(visitor)
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            Value::String(v) => visitor.visit_borrowed_str(v),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_str(visitor)
    }

    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            Value::String(v) => visitor.visit_borrowed_str(v),
            Value::Array(v) => visit_array_ref(v, visitor, self.1),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_bytes(visitor)
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match *self.0 {
            Value::Null => visitor.visit_unit(),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_unit_struct<V>(self, _name: &'static str, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_unit(visitor)
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            Value::Array(v) => visit_array_ref(v, visitor, self.1),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_tuple<V>(self, _len: usize, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_seq(visitor)
    }

    fn deserialize_map<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            Value::Object(v) => visit_map_ref(v, visitor, self.1),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self.0 {
            Value::Array(v) => visit_array_ref(v, visitor, self.1),
            Value::Object(v) => visit_map_ref(v, visitor, self.1),
            _ => Err(self.invalid_type(&visitor)),
        }
    }

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_str(visitor)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }
}

struct EnumRefDeserializer<'de> {
    variant: &'de str,
    value: Option<&'de Value>,
    depth: u8,
}

impl<'de> EnumAccess<'de> for EnumRefDeserializer<'de> {
    type Error = Error;
    type Variant = VariantRefDeserializer<'de>;

    fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self::Variant), Error>
    where
        V: DeserializeSeed<'de>,
    {
        let variant = de::value::BorrowedStrDeserializer::new(self.variant);
        let visitor = VariantRefDeserializer {
            value: self.value,
            depth: self.depth,
        };
        seed.deserialize(variant).map(|v| (v, visitor))
    }
}

struct VariantRefDeserializer<'de> {
    value: Option<&'de Value>,
    depth: u8,
}

impl<'de> VariantAccess<'de> for VariantRefDeserializer<'de> {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        match self.value {
            Some(value) => Deserialize::deserialize(ValueRef(value, self.depth)),
            None => Ok(()),
        }
    }

    fn newtype_variant_seed<T>(self, seed: T) -> Result<T::Value, Error>
    where
        T: DeserializeSeed<'de>,
    {
        match self.value {
            Some(value) => seed.deserialize(ValueRef(value, self.depth)),
            None => Err(serde::de::Error::invalid_type(
                Unexpected::UnitVariant,
                &"newtype variant",
            )),
        }
    }

    fn tuple_variant<V>(self, _len: usize, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Some(Value::Array(v)) => visit_array_ref(v, visitor, self.depth),
            Some(other) => Err(serde::de::Error::invalid_type(
                other.unexpected(),
                &"tuple variant",
            )),
            None => Err(serde::de::Error::invalid_type(
                Unexpected::UnitVariant,
                &"tuple variant",
            )),
        }
    }

    fn struct_variant<V>(
        self,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Some(Value::Object(v)) => visit_map_ref(v, visitor, self.depth),
            Some(Value::Array(v)) => visit_array_ref(v, visitor, self.depth),
            Some(other) => Err(serde::de::Error::invalid_type(
                other.unexpected(),
                &"struct variant",
            )),
            None => Err(serde::de::Error::invalid_type(
                Unexpected::UnitVariant,
                &"struct variant",
            )),
        }
    }
}

struct SeqRefDeserializer<'de> {
    iter: slice::Iter<'de, Value>,
    depth: u8,
}

impl<'de> SeqRefDeserializer<'de> {
    fn new(slice: &'de [Value], depth: u8) -> Self {
        SeqRefDeserializer {
            iter: slice.iter(),
            depth,
        }
    }
}

impl<'de> SeqAccess<'de> for SeqRefDeserializer<'de> {
    type Error = Error;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Error>
    where
        T: DeserializeSeed<'de>,
    {
        match self.iter.next() {
            Some(value) => seed.deserialize(ValueRef(value, self.depth)).map(Some),
            None => Ok(None),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        match self.iter.size_hint() {
            (lower, Some(upper)) if lower == upper => Some(upper),
            _ => None,
        }
    }
}

struct MapRefDeserializer<'de> {
    iter: <&'de Map<String, Value> as IntoIterator>::IntoIter,
    value: Option<&'de Value>,
    depth: u8,
}

impl<'de> MapRefDeserializer<'de> {
    fn new(map: &'de Map<String, Value>, depth: u8) -> Self {
        MapRefDeserializer {
            iter: map.into_iter(),
            value: None,
            depth,
        }
    }
}

impl<'de> MapAccess<'de> for MapRefDeserializer<'de> {
    type Error = Error;

    fn next_key_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Error>
    where
        T: DeserializeSeed<'de>,
    {
        match self.iter.next() {
            Some((key, value)) => {
                self.value = Some(value);
                let key_de = MapKeyDeserializer {
                    key: Cow::Borrowed(&**key),
                };
                seed.deserialize(key_de).map(Some)
            }
            None => Ok(None),
        }
    }

    fn next_value_seed<T>(&mut self, seed: T) -> Result<T::Value, Error>
    where
        T: DeserializeSeed<'de>,
    {
        match self.value.take() {
            Some(value) => seed.deserialize(ValueRef(value, self.depth)),
            None => Err(serde::de::Error::custom("value is missing")),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        match self.iter.size_hint() {
            (lower, Some(upper)) if lower == upper => Some(upper),
            _ => None,
        }
    }
}

struct MapKeyDeserializer<'de> {
    key: Cow<'de, str>,
}

macro_rules! deserialize_numeric_key {
    ($method:ident) => {
        deserialize_numeric_key!($method, deserialize_number);
    };

    ($method:ident, $using:ident) => {
        fn $method<V>(self, visitor: V) -> Result<V::Value, Error>
        where
            V: Visitor<'de>,
        {
            let mut de = crate::Deserializer::from_str(&self.key);

            match tri!(de.peek()) {
                Some(b'0'..=b'9' | b'-') => {}
                _ => return Err(Error::syntax(ErrorCode::ExpectedNumericKey, 0, 0)),
            }

            let number = tri!(de.$using(visitor));

            if tri!(de.peek()).is_some() {
                return Err(Error::syntax(ErrorCode::ExpectedNumericKey, 0, 0));
            }

            Ok(number)
        }
    };
}

impl<'de> serde::Deserializer<'de> for MapKeyDeserializer<'de> {
    type Error = Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        BorrowedCowStrDeserializer::new(self.key).deserialize_any(visitor)
    }

    deserialize_numeric_key!(deserialize_i8);
    deserialize_numeric_key!(deserialize_i16);
    deserialize_numeric_key!(deserialize_i32);
    deserialize_numeric_key!(deserialize_i64);
    deserialize_numeric_key!(deserialize_u8);
    deserialize_numeric_key!(deserialize_u16);
    deserialize_numeric_key!(deserialize_u32);
    deserialize_numeric_key!(deserialize_u64);
    #[cfg(not(feature = "float_roundtrip"))]
    deserialize_numeric_key!(deserialize_f32);
    deserialize_numeric_key!(deserialize_f64);

    #[cfg(feature = "float_roundtrip")]
    deserialize_numeric_key!(deserialize_f32, do_deserialize_f32);
    deserialize_numeric_key!(deserialize_i128, do_deserialize_i128);
    deserialize_numeric_key!(deserialize_u128, do_deserialize_u128);

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        if self.key == "true" {
            visitor.visit_bool(true)
        } else if self.key == "false" {
            visitor.visit_bool(false)
        } else {
            Err(serde::de::Error::invalid_type(
                Unexpected::Str(&self.key),
                &visitor,
            ))
        }
    }

    #[inline]
    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        // Map keys cannot be null.
        visitor.visit_some(self)
    }

    #[inline]
    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: Visitor<'de>,
    {
        BorrowedCowStrDeserializer::new(self.key).deserialize_enum(name, variants, visitor)
    }

    forward_to_deserialize_any! {
        char str string bytes byte_buf unit unit_struct seq tuple tuple_struct
        map struct identifier ignored_any
    }
}

struct KeyClassifier;

enum KeyClass {
    Map(String),
    #[cfg(feature = "arbitrary_precision")]
    Number,
    #[cfg(feature = "raw_value")]
    RawValue,
}

impl<'de> DeserializeSeed<'de> for KeyClassifier {
    type Value = KeyClass;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[cfg(any(feature = "arbitrary_precision", feature = "raw_value"))]
        {
            deserializer.deserialize_any(self)
        }
        #[cfg(not(any(feature = "arbitrary_precision", feature = "raw_value")))]
        {
            deserializer.deserialize_str(self)
        }
    }
}

impl<'de> Visitor<'de> for KeyClassifier {
    type Value = KeyClass;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a string key")
    }

    fn visit_str<E>(self, s: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(KeyClass::Map(s.to_owned()))
    }

    #[cfg(any(feature = "std", feature = "alloc"))]
    fn visit_string<E>(self, s: String) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(KeyClass::Map(s))
    }

    #[cfg(any(feature = "arbitrary_precision", feature = "raw_value"))]
    fn visit_newtype_struct<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        match <&str>::deserialize(deserializer)? {
            #[cfg(feature = "arbitrary_precision")]
            crate::number::TOKEN => Ok(KeyClass::Number),
            #[cfg(feature = "raw_value")]
            crate::raw::TOKEN => Ok(KeyClass::RawValue),
            _ => Err(de::Error::custom("unexpected private JSON map key")),
        }
    }
}

impl Value {
    #[cold]
    fn invalid_type<E>(&self, exp: &dyn Expected) -> E
    where
        E: serde::de::Error,
    {
        serde::de::Error::invalid_type(self.unexpected(), exp)
    }

    #[cold]
    fn unexpected(&self) -> Unexpected {
        match self {
            Value::Null => Unexpected::Unit,
            Value::Bool(b) => Unexpected::Bool(*b),
            Value::Number(n) => n.unexpected(),
            Value::String(s) => Unexpected::Str(s),
            Value::Array(_) => Unexpected::Seq,
            Value::Object(_) => Unexpected::Map,
        }
    }
}

struct BorrowedCowStrDeserializer<'de> {
    value: Cow<'de, str>,
}

impl<'de> BorrowedCowStrDeserializer<'de> {
    fn new(value: Cow<'de, str>) -> Self {
        BorrowedCowStrDeserializer { value }
    }
}

impl<'de> de::Deserializer<'de> for BorrowedCowStrDeserializer<'de> {
    type Error = Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Error>
    where
        V: de::Visitor<'de>,
    {
        match self.value {
            Cow::Borrowed(string) => visitor.visit_borrowed_str(string),
            #[cfg(any(feature = "std", feature = "alloc"))]
            Cow::Owned(string) => visitor.visit_string(string),
            #[cfg(not(any(feature = "std", feature = "alloc")))]
            Cow::Owned(_) => unreachable!(),
        }
    }

    fn deserialize_enum<V>(
        self,
        _name: &str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: de::Visitor<'de>,
    {
        visitor.visit_enum(self)
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct identifier ignored_any
    }
}

impl<'de> de::EnumAccess<'de> for BorrowedCowStrDeserializer<'de> {
    type Error = Error;
    type Variant = UnitOnly;

    fn variant_seed<T>(self, seed: T) -> Result<(T::Value, Self::Variant), Error>
    where
        T: de::DeserializeSeed<'de>,
    {
        let value = tri!(seed.deserialize(self));
        Ok((value, UnitOnly))
    }
}

struct UnitOnly;

impl<'de> de::VariantAccess<'de> for UnitOnly {
    type Error = Error;

    fn unit_variant(self) -> Result<(), Error> {
        Ok(())
    }

    fn newtype_variant_seed<T>(self, _seed: T) -> Result<T::Value, Error>
    where
        T: de::DeserializeSeed<'de>,
    {
        Err(de::Error::invalid_type(
            Unexpected::UnitVariant,
            &"newtype variant",
        ))
    }

    fn tuple_variant<V>(self, _len: usize, _visitor: V) -> Result<V::Value, Error>
    where
        V: de::Visitor<'de>,
    {
        Err(de::Error::invalid_type(
            Unexpected::UnitVariant,
            &"tuple variant",
        ))
    }

    fn struct_variant<V>(
        self,
        _fields: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, Error>
    where
        V: de::Visitor<'de>,
    {
        Err(de::Error::invalid_type(
            Unexpected::UnitVariant,
            &"struct variant",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use serde_derive::{Deserialize, Serialize};

    #[derive(Debug, PartialEq, Deserialize, Serialize)]
    enum Example {
        Empty(),
        Tuple(#[serde(default)] u32, #[serde(default)] bool),
        Struct { n: u32 },
    }

    #[test]
    fn value_deserialize_and_serialize_reject_excessive_container_depth() {
        use alloc::string::ToString as _;

        fn wrap(depth: u8) -> Value {
            (0..depth).fold(Value::Bool(true), |value, i| {
                if i % 2 == 0 {
                    Value::Array(alloc::vec![value])
                } else {
                    Value::Object(Map::from_iter([(String::from("child"), value)]))
                }
            })
        }

        let below = wrap(VALUE_CONVERSION_DEPTH);
        assert_eq!(Value::deserialize(&below).unwrap(), below);
        assert_eq!(crate::to_value(&below).unwrap(), below);
        assert_eq!(crate::from_value::<Value>(below.clone()).unwrap(), below);
        let above = wrap(VALUE_CONVERSION_DEPTH + 1);
        assert_eq!(
            Value::deserialize(&above).unwrap_err().to_string(),
            "recursion limit exceeded",
        );
        assert_eq!(
            crate::to_value(&above).unwrap_err().to_string(),
            "recursion limit exceeded",
        );
        assert_eq!(
            crate::to_string(&above).unwrap_err().to_string(),
            "recursion limit exceeded",
        );

        // The owning entrypoint also has to dispose of a rejected tree.
        let deep = (0..20_000).fold(Value::Null, |value, _| Value::Array(alloc::vec![value]));
        assert!(Value::deserialize(&deep).is_err());
        assert!(crate::to_value(&deep).is_err());
        assert_eq!(
            crate::from_value::<Value>(deep).unwrap_err().to_string(),
            "recursion limit exceeded",
        );
    }

    #[test]
    fn enum_sequence_representations() {
        for (text, expected) in [
            (r#"{"Empty":[]}"#, Example::Empty()),
            (r#"{"Tuple":[]}"#, Example::Tuple(0, false)),
            (r#"{"Tuple":[7,true]}"#, Example::Tuple(7, true)),
            (r#"{"Struct":[7]}"#, Example::Struct { n: 7 }),
            (r#"{"Struct":{"n":7}}"#, Example::Struct { n: 7 }),
        ] {
            let value: Value = crate::from_str(text).unwrap();
            assert_eq!(crate::from_str::<Example>(text).unwrap(), expected);
            assert_eq!(Example::deserialize(&value).unwrap(), expected);
            assert_eq!(crate::from_value::<Example>(value).unwrap(), expected);
        }
        let empty = crate::to_value(Example::Empty()).unwrap();
        assert_eq!(empty, crate::json!({"Empty": []}));
        for text in [
            r#"{"Empty":[1]}"#,
            r#"{"Struct":[]}"#,
            r#"{"Struct":[7,8]}"#,
        ] {
            let value: Value = crate::from_str(text).unwrap();
            assert!(Example::deserialize(&value).is_err());
            assert!(crate::from_value::<Example>(value).is_err());
        }
    }

    #[test]
    fn direct_map_wrapper_callbacks() {
        #[derive(Debug, PartialEq, Deserialize)]
        struct Wrapped(Map<String, Value>);

        let map: Map<String, Value> = crate::from_str(r#"{"n":7}"#).unwrap();
        assert_eq!(
            Option::<Map<String, Value>>::deserialize(map.clone()).unwrap(),
            Some(map.clone())
        );
        assert_eq!(
            Option::<Map<String, Value>>::deserialize(&map).unwrap(),
            Some(map.clone())
        );
        assert_eq!(
            Wrapped::deserialize(map.clone()).unwrap(),
            Wrapped(map.clone())
        );
        assert_eq!(Wrapped::deserialize(&map).unwrap(), Wrapped(map));
    }

    #[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
    struct EnumName<T>(T);

    impl<'de, T> Deserialize<'de> for EnumName<T>
    where
        T: Deserialize<'de>,
    {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: de::Deserializer<'de>,
        {
            struct NameVisitor<T>(core::marker::PhantomData<T>);

            impl<'de, T> Visitor<'de> for NameVisitor<T>
            where
                T: Deserialize<'de>,
            {
                type Value = EnumName<T>;

                fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                    formatter.write_str("a unit enum")
                }

                fn visit_enum<A>(self, data: A) -> Result<Self::Value, A::Error>
                where
                    A: EnumAccess<'de>,
                {
                    let (name, variant) = data.variant()?;
                    variant.unit_variant()?;
                    Ok(EnumName(name))
                }
            }

            deserializer.deserialize_enum("EnumName", &[], NameVisitor(core::marker::PhantomData))
        }
    }

    #[test]
    fn enum_identifier_borrows_from_value_and_map_key() {
        for text in [r#""V""#, r#"{"V":null}"#] {
            let value: Value = crate::from_str(text).unwrap();
            let key = match &value {
                Value::String(s) => s.as_str(),
                Value::Object(map) => map.keys().next().unwrap().as_str(),
                _ => unreachable!(),
            };
            let EnumName(name) = EnumName::<&str>::deserialize(&value).unwrap();
            assert_eq!(name, "V");
            assert_eq!(name.as_ptr(), key.as_ptr());
        }

        let map: Map<String, Value> = crate::from_str(r#"{"V":7}"#).unwrap();
        let borrowed = BTreeMap::<EnumName<&str>, u32>::deserialize(&map).unwrap();
        assert_eq!(borrowed[&EnumName("V")], 7);
        let name = borrowed.keys().next().unwrap().0;
        assert_eq!(name.as_ptr(), map.keys().next().unwrap().as_ptr());
        assert!(BTreeMap::<EnumName<&str>, u32>::deserialize(map.clone()).is_err());
        let owned = BTreeMap::<EnumName<String>, u32>::deserialize(map).unwrap();
        assert_eq!(owned[&EnumName(String::from("V"))], 7);
    }

    #[test]
    fn array_size_hints_are_cautious() {
        struct EmptySeq;
        impl<'de> SeqAccess<'de> for EmptySeq {
            type Error = Error;

            fn next_element_seed<T>(&mut self, _seed: T) -> Result<Option<T::Value>, Error>
            where
                T: DeserializeSeed<'de>,
            {
                Ok(None)
            }

            fn size_hint(&self) -> Option<usize> {
                Some(usize::MAX)
            }
        }

        let input = Value::Array(alloc::vec![Value::Null; 1025]);
        for output in [
            Value::deserialize(&input).unwrap(),
            Value::deserialize(input).unwrap(),
        ] {
            match output {
                Value::Array(values) => {
                    assert_eq!(values.len(), 1025);
                    assert_eq!(values.capacity(), 1025);
                }
                _ => unreachable!(),
            }
        }
        let oversized = de::value::SeqAccessDeserializer::new(EmptySeq);
        match Value::deserialize(oversized).unwrap() {
            Value::Array(values) => {
                assert!(values.is_empty());
                assert!(values.capacity() <= 1024 * 1024 / core::mem::size_of::<Value>());
            }
            _ => unreachable!(),
        }
    }

    #[cfg(any(feature = "arbitrary_precision", feature = "raw_value"))]
    #[test]
    fn marker_names_are_ordinary_object_keys() {
        for text in [
            r#"{"$serde_json::private::Number":"123"}"#,
            r#"{"$serde_json::private::RawValue":"false"}"#,
            r#"{"$serde_json::private::Number":{"child":true},"after":null}"#,
            r#"{"$serde_json::private::RawValue":"not JSON","after":null}"#,
            r#"{"before":null,"$serde_json::private::Number":"not a number"}"#,
            r#"{"before":null,"\u0024serde_json::private::RawValue":[1,2]}"#,
        ] {
            let expected: Map<String, Value> = crate::from_str(text).unwrap();
            let expected = Value::Object(expected);
            assert_eq!(crate::from_str::<Value>(text).unwrap(), expected);
            assert_eq!(
                crate::from_slice::<Value>(text.as_bytes()).unwrap(),
                expected
            );
            #[cfg(feature = "std")]
            assert_eq!(
                crate::from_reader::<_, Value>(text.as_bytes()).unwrap(),
                expected
            );
            assert_eq!(Value::deserialize(&expected).unwrap(), expected);
            assert_eq!(Value::deserialize(expected.clone()).unwrap(), expected);
        }
    }

    #[cfg(feature = "arbitrary_precision")]
    #[test]
    fn tagged_number_survives_deserialization_and_serde_buffering() {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Buffered {
            Value { value: Value },
            Number { number: Number },
        }

        let text = "12345678901234567890123456789012345678901234567890";
        let number: Number = text.parse().unwrap();
        let value = Value::Number(number.clone());
        assert_eq!(crate::from_str::<Value>(text).unwrap(), value);
        assert_eq!(crate::from_str::<Number>(text).unwrap(), number);
        assert_eq!(Value::deserialize(&value).unwrap(), value);
        assert_eq!(Value::deserialize(value.clone()).unwrap(), value);
        assert_eq!(Number::deserialize(&value).unwrap(), number);
        assert_eq!(Number::deserialize(value.clone()).unwrap(), number);
        assert_eq!(crate::to_value(&number).unwrap(), value);
        assert_eq!(crate::to_string(&number).unwrap(), text);

        let buffered_value = alloc::format!(r#"{{"value":{text}}}"#);
        match crate::from_str::<Buffered>(&buffered_value).unwrap() {
            Buffered::Value { value: decoded } => assert_eq!(decoded, value),
            _ => unreachable!(),
        }
        let buffered_number = alloc::format!(r#"{{"number":{text}}}"#);
        match crate::from_str::<Buffered>(&buffered_number).unwrap() {
            Buffered::Number { number: decoded } => assert_eq!(decoded, number),
            _ => unreachable!(),
        }
        match crate::from_str::<Buffered>(r#"{"value":{"$serde_json::private::Number":"123"}}"#)
            .unwrap()
        {
            Buffered::Value { value: decoded } => {
                assert_eq!(decoded["$serde_json::private::Number"], "123");
            }
            _ => unreachable!(),
        }
    }

    #[cfg(feature = "raw_value")]
    #[test]
    fn raw_value_transport_keeps_ownership_and_data() {
        use crate::value::RawValue;
        use alloc::boxed::Box;

        let text = r#"{ "$serde_json::private::RawValue": "false" }"#;
        let borrowed: &RawValue = crate::from_str(text).unwrap();
        let boxed: Box<RawValue> = crate::from_str(text).unwrap();
        assert_eq!(borrowed.get().as_ptr(), text.as_ptr());
        assert_eq!(boxed.get(), text);
        #[cfg(feature = "std")]
        assert_eq!(
            crate::from_reader::<_, Box<RawValue>>(text.as_bytes())
                .unwrap()
                .get(),
            text
        );
        assert_eq!(crate::to_string(borrowed).unwrap(), text);
        assert_eq!(crate::to_string(&boxed).unwrap(), text);

        let expected: Value = crate::from_str(text).unwrap();
        assert!(expected.is_object());
        assert_eq!(crate::to_value(&boxed).unwrap(), expected);
        assert_eq!(Value::deserialize(borrowed).unwrap(), expected);
        let Value::Object(map) = expected.clone() else {
            unreachable!()
        };
        assert_eq!(
            Box::<RawValue>::deserialize(&map).unwrap().get(),
            expected.to_string()
        );
        assert_eq!(
            Box::<RawValue>::deserialize(map).unwrap().get(),
            expected.to_string()
        );

        assert_eq!(
            Value::deserialize(de::value::MapAccessDeserializer::new(
                crate::raw::BorrowedRawDeserializer {
                    raw_value: Some(text),
                }
            ))
            .unwrap(),
            expected
        );
    }
}
