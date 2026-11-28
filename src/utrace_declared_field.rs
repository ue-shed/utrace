//! Fixed-size numeric fields resolved once from an event declaration.
//!
//! Providers resolve a [`NumericField`] per declared event type when the
//! dispatch route is derived, so the per-event path only slices bytes at the
//! cached offset. Every read is bounds-checked against the event payload.

use crate::utrace::{EventTypeInfo, FieldFamily};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NumericKind {
    Unsigned,
    Signed,
    Float,
}

/// One fixed-size, little-endian numeric field of a declared event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NumericField {
    offset: u16,
    width: u8,
    kind: NumericKind,
}

impl NumericField {
    /// Resolves a field of any numeric shape: 1/2/4/8-byte integers and
    /// 4/8-byte floats. `None` when the declaration lacks the field or
    /// declares it with another shape.
    pub(crate) fn resolve(event: &EventTypeInfo, name: &str) -> Option<Self> {
        let field = event.fields.iter().find(|field| field.name == name)?;
        if field.family != FieldFamily::Regular {
            return None;
        }
        let width = u8::try_from(field.size).ok()?;
        let type_name = field.type_name.as_str();
        let kind = if type_name.starts_with("uint") {
            NumericKind::Unsigned
        } else if type_name.starts_with("int") {
            NumericKind::Signed
        } else if type_name.starts_with("float") {
            NumericKind::Float
        } else {
            return None;
        };
        let valid_width = match kind {
            NumericKind::Float => matches!(width, 4 | 8),
            NumericKind::Unsigned | NumericKind::Signed => matches!(width, 1 | 2 | 4 | 8),
        };
        valid_width.then_some(Self {
            offset: field.offset,
            width,
            kind,
        })
    }

    /// Resolves a field that must hold an unsigned integer of any width.
    pub(crate) fn unsigned(event: &EventTypeInfo, name: &str) -> Option<Self> {
        Self::resolve(event, name).filter(|field| field.kind == NumericKind::Unsigned)
    }

    /// Resolves a field that must hold a signed or unsigned integer.
    pub(crate) fn integer(event: &EventTypeInfo, name: &str) -> Option<Self> {
        Self::resolve(event, name).filter(|field| field.kind != NumericKind::Float)
    }

    /// Offset one past the field's last byte within the event payload.
    pub(crate) fn end(self) -> u32 {
        u32::from(self.offset) + u32::from(self.width)
    }

    fn bytes(self, data: &[u8]) -> Option<&[u8]> {
        let start = usize::from(self.offset);
        data.get(start..start.checked_add(usize::from(self.width))?)
    }

    /// Little-endian bits, zero-extended to 64 bits. This is the value of an
    /// unsigned field; signed and float fields need [`Self::read_integer`] or
    /// [`Self::read_f64`].
    pub(crate) fn read_bits(self, data: &[u8]) -> Option<u64> {
        let bytes = self.bytes(data)?;
        let mut buffer = [0_u8; 8];
        buffer[..bytes.len()].copy_from_slice(bytes);
        Some(u64::from_le_bytes(buffer))
    }

    /// Integer value honouring the declared signedness. `None` for floats.
    pub(crate) fn read_integer(self, data: &[u8]) -> Option<i128> {
        let bits = self.read_bits(data)?;
        match self.kind {
            NumericKind::Unsigned => Some(i128::from(bits)),
            NumericKind::Signed => Some(i128::from(self.sign_extend(bits))),
            NumericKind::Float => None,
        }
    }

    /// Value as `f64`, converting integers.
    pub(crate) fn read_f64(self, data: &[u8]) -> Option<f64> {
        match self.kind {
            NumericKind::Unsigned => self.read_bits(data).map(|value| value as f64),
            NumericKind::Signed => self
                .read_bits(data)
                .map(|bits| self.sign_extend(bits) as f64),
            NumericKind::Float => {
                let bytes = self.bytes(data)?;
                match bytes.len() {
                    4 => Some(f64::from(f32::from_le_bytes(bytes.try_into().ok()?))),
                    8 => Some(f64::from_le_bytes(bytes.try_into().ok()?)),
                    _ => None,
                }
            }
        }
    }

    fn sign_extend(self, bits: u64) -> i64 {
        let shift = 64 - 8 * u32::from(self.width);
        ((bits << shift) as i64) >> shift
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utrace::FieldInfo;

    fn event(fields: &[(&str, u16, u16, &str, FieldFamily)]) -> EventTypeInfo {
        EventTypeInfo {
            uid: 1,
            logger: "Test".to_owned(),
            event: "Event".to_owned(),
            flags: Default::default(),
            fields: fields
                .iter()
                .map(|(name, offset, size, type_name, family)| FieldInfo {
                    name: (*name).to_owned(),
                    offset: *offset,
                    size: *size,
                    family: *family,
                    type_name: (*type_name).to_owned(),
                    ref_uid: None,
                })
                .collect(),
        }
    }

    #[test]
    fn resolves_by_declared_shape_and_rejects_others() {
        let event = event(&[
            ("U", 0, 4, "uint32", FieldFamily::Regular),
            ("I", 4, 2, "int16", FieldFamily::Regular),
            ("F", 6, 4, "float32", FieldFamily::Regular),
            ("Odd", 10, 3, "uint32", FieldFamily::Regular),
            ("Text", 13, 0, "ansi_string", FieldFamily::Regular),
        ]);
        assert!(NumericField::unsigned(&event, "U").is_some());
        assert!(NumericField::unsigned(&event, "I").is_none());
        assert!(NumericField::integer(&event, "I").is_some());
        assert!(NumericField::integer(&event, "F").is_none());
        assert!(NumericField::resolve(&event, "F").is_some());
        assert!(NumericField::resolve(&event, "Odd").is_none());
        assert!(NumericField::resolve(&event, "Text").is_none());
        assert!(NumericField::resolve(&event, "Missing").is_none());
        assert_eq!(
            NumericField::resolve(&event, "F").map(NumericField::end),
            Some(10)
        );
    }

    #[test]
    fn reads_are_bounded_and_honour_signedness() {
        let event = event(&[
            ("U", 0, 4, "uint32", FieldFamily::Regular),
            ("I", 4, 2, "int16", FieldFamily::Regular),
            ("F", 6, 4, "float32", FieldFamily::Regular),
        ]);
        let unsigned = NumericField::resolve(&event, "U").unwrap();
        let signed = NumericField::resolve(&event, "I").unwrap();
        let float = NumericField::resolve(&event, "F").unwrap();
        let mut data = 0xffff_fffe_u32.to_le_bytes().to_vec();
        data.extend_from_slice(&(-3_i16).to_le_bytes());
        data.extend_from_slice(&0.5_f32.to_le_bytes());

        assert_eq!(unsigned.read_bits(&data), Some(0xffff_fffe));
        assert_eq!(unsigned.read_integer(&data), Some(0xffff_fffe));
        assert_eq!(signed.read_bits(&data), Some(0xfffd));
        assert_eq!(signed.read_integer(&data), Some(-3));
        assert_eq!(signed.read_f64(&data), Some(-3.0));
        assert_eq!(float.read_integer(&data), None);
        assert_eq!(float.read_f64(&data), Some(0.5));

        for end in 0..data.len() {
            assert_eq!(float.read_f64(&data[..end]), None);
        }
        assert_eq!(unsigned.read_bits(&data[..3]), None);
        assert_eq!(signed.read_integer(&data[..5]), None);
    }
}
