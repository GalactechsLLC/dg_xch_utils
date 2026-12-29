use crate::clvm::program::Program;
use crate::clvm::sexp::SExp;
use crate::formatting::prep_hex_str;
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use hex::{decode, encode};
use serde::de::Visitor;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::io::{Cursor, Error, ErrorKind};
use std::str::FromStr;

#[derive(Clone)]
pub struct UnsizedBytes {
    pub bytes: Vec<u8>,
}
impl UnsizedBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }
}

impl From<&[u8]> for UnsizedBytes {
    fn from(bytes: &[u8]) -> Self {
        UnsizedBytes::new(bytes.to_vec())
    }
}

impl TryFrom<String> for UnsizedBytes {
    type Error = hex::FromHexError;
    fn try_from(hex: String) -> Result<Self, Self::Error> {
        Self::try_from(hex.as_str())
    }
}

impl TryFrom<&String> for UnsizedBytes {
    type Error = hex::FromHexError;
    fn try_from(hex: &String) -> Result<Self, Self::Error> {
        Self::try_from(hex.as_str())
    }
}

impl TryFrom<&str> for UnsizedBytes {
    type Error = hex::FromHexError;
    fn try_from(hex: &str) -> Result<Self, Self::Error> {
        decode(prep_hex_str(hex)).map(Self::new)
    }
}

impl FromStr for UnsizedBytes {
    type Err = hex::FromHexError;

    fn from_str(hex: &str) -> Result<Self, Self::Err> {
        hex.try_into()
    }
}

impl From<&UnsizedBytes> for SExp<'static> {
    fn from(bytes: &UnsizedBytes) -> SExp<'static> {
        SExp::from(bytes.bytes.clone())
    }
}

impl<'a> TryFrom<Program<'a>> for UnsizedBytes {
    type Error = Error;

    fn try_from(value: Program) -> Result<Self, Self::Error> {
        let vec = value
            .as_vec()
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "Program is not a valid $name"))?;
        Ok(Self::new(vec))
    }
}

impl<'a> TryFrom<&Program<'a>> for UnsizedBytes {
    type Error = Error;

    fn try_from(value: &Program) -> Result<Self, Self::Error> {
        let vec = value
            .as_vec()
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "Program is not a valid $name"))?;
        Ok(Self::new(vec))
    }
}
impl std::hash::Hash for UnsizedBytes {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.bytes.hash(state);
    }
}

impl PartialEq for UnsizedBytes {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}
impl Eq for UnsizedBytes {}

impl Serialize for UnsizedBytes {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.to_string().as_str())
    }
}

struct UnsizedBytesVisitor;

impl Visitor<'_> for UnsizedBytesVisitor {
    type Value = UnsizedBytes;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("Expecting a hex String, or byte array")
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        UnsizedBytes::try_from(value).map_err(E::custom)
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        UnsizedBytes::try_from(value).map_err(E::custom)
    }
}

impl<'a> Deserialize<'a> for UnsizedBytes {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'a>,
    {
        match deserializer.deserialize_string(UnsizedBytesVisitor) {
            Ok(hex) => Ok(hex),
            Err(er) => Err(er),
        }
    }
}

impl fmt::Display for UnsizedBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{}", encode(&self.bytes))
    }
}

impl Default for UnsizedBytes {
    fn default() -> UnsizedBytes {
        UnsizedBytes::new(vec![])
    }
}

impl fmt::Debug for UnsizedBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{}", encode(&self.bytes))
    }
}
impl ChiaSerialize for UnsizedBytes {
    fn to_bytes(&self, version: ChiaProtocolVersion) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::with_capacity(4 + self.bytes.len());
        self.append_bytes(&mut bytes, version)?;
        Ok(bytes)
    }
    fn append_bytes(
        &self,
        bytes: &mut Vec<u8>,
        _version: ChiaProtocolVersion,
    ) -> Result<(), Error> {
        let length = u32::try_from(self.bytes.len())
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "byte string exceeds wire length"))?;
        bytes.extend_from_slice(&length.to_be_bytes());
        bytes.extend_from_slice(&self.bytes);
        Ok(())
    }
    fn from_bytes(bytes: &mut Cursor<&[u8]>, version: ChiaProtocolVersion) -> Result<Self, Error>
    where
        Self: Sized,
    {
        let bytes: Vec<u8> = Vec::from_bytes(bytes, version)?;
        Ok(Self { bytes })
    }
}
