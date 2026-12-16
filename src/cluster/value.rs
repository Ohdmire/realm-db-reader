//! Decoding of column values from cluster leaves for the modern file formats.
//!
//! Each column's slot in a cluster leaf either holds a ref to a typed array,
//! or zero (meaning every value in the leaf is the column's default). The
//! array type depends on the column key's type and attributes.

use chrono::TimeZone;

use crate::array::RealmRef;
use crate::cluster::{GroupSharedInfo, KeyRowIndex, column_types, spec::SpecColumn};
use crate::realm::NodeView;
use crate::utils::read_array_value;
use crate::value::{Link, Value};

/// Read the raw ref stored for a column in a (parsed) leaf array, or `None`
/// when the slot is absent or zero (all-default).
#[inline(always)]
fn column_ref(leaf_node: NodeView<'_>, col_key_index: usize) -> Option<RealmRef> {
    let slot = col_key_index + 1;
    if slot >= leaf_node.size() {
        return None;
    }
    leaf_node.get_ref(slot)
}

/// The default value for a column, used when its leaf slot is absent or zero,
/// or when the leaf is in the compact form.
#[inline]
fn default_value(column: &SpecColumn) -> Value {
    use column_types as t;

    if column.col_key.is_list() {
        return match column.col_key.column_type() {
            t::LINK => Value::LinkList(Vec::new()),
            _ => Value::List(Vec::new()),
        };
    }

    let nullable = column.col_key.is_nullable();
    match column.col_key.column_type() {
        t::INT if !nullable => Value::Int(0),
        t::BOOL if !nullable => Value::Bool(false),
        t::FLOAT => Value::Float(0.0),
        t::DOUBLE => Value::Double(0.0),
        _ => Value::None,
    }
}

/// Pre-parsed decoder for a single column within a single cluster leaf (or list
/// leaf). Preparing this once per leaf avoids re-parsing node headers,
/// sub-arrays (`offsets`/`blobs`/`nulls`, `seconds`/`nanos`), null sentinels,
/// and link target indices on every row.
pub(crate) enum LeafColumnDecoder<'a> {
    Default(Value),
    Int {
        payload: &'a [u8],
        width: u8,
    },
    IntNullable {
        payload: &'a [u8],
        width: u8,
        null_sentinel: i64,
    },
    Bool {
        payload: &'a [u8],
        width: u8,
        nullable: bool,
    },
    Float {
        payload: &'a [u8],
        width: usize,
        nullable: bool,
    },
    Double {
        payload: &'a [u8],
        width: usize,
        nullable: bool,
    },
    ShortString {
        payload: &'a [u8],
        width: usize,
    },
    SmallBlobString {
        offsets_payload: &'a [u8],
        offsets_width: u8,
        blobs_payload: &'a [u8],
        nulls: Option<(&'a [u8], u8)>,
    },
    BigBlobString {
        node: NodeView<'a>,
    },
    SmallBlobBinary {
        offsets_payload: &'a [u8],
        offsets_width: u8,
        blobs_payload: &'a [u8],
        nulls: Option<(&'a [u8], u8)>,
    },
    BigBlobBinary {
        node: NodeView<'a>,
    },
    Timestamp {
        sec_payload: &'a [u8],
        sec_width: u8,
        sec_null: i64,
        nano_payload: &'a [u8],
        nano_width: u8,
    },
    Uuid {
        payload: &'a [u8],
        count: usize,
    },
    ObjectId {
        payload: &'a [u8],
        count: usize,
    },
    Link {
        payload: &'a [u8],
        width: u8,
        target_table: usize,
        target_index: &'a KeyRowIndex,
        mmap: &'a [u8],
    },
    LinkList {
        refs_node: NodeView<'a>,
        target_table: usize,
        target_index: &'a KeyRowIndex,
    },
    List {
        refs_node: NodeView<'a>,
        col_type: u8,
        nullable: bool,
        default_val: Value,
    },
    Mixed {
        node: NodeView<'a>,
    },
}

impl<'a> LeafColumnDecoder<'a> {
    /// Prepare a decoder for `column` in `leaf_node`.
    pub(crate) fn prepare(
        shared: &'a GroupSharedInfo,
        table_number: usize,
        leaf_node: NodeView<'a>,
        column: &SpecColumn,
    ) -> crate::RealmResult<Self> {
        let Some(ref_) = column_ref(leaf_node, column.col_key.index()) else {
            return Ok(Self::Default(default_value(column)));
        };

        let mmap = shared.realm.bytes();
        let node = NodeView::from_ref(mmap, ref_)?;
        let ty = column.col_key.column_type();
        let nullable = column.col_key.is_nullable();

        if column.col_key.is_list() {
            if ty == column_types::LINK {
                let target_table = link_target(table_number, column)?;
                let target_index = shared.tables[target_table].key_index(&shared.realm)?;
                return Ok(Self::LinkList {
                    refs_node: node,
                    target_table,
                    target_index,
                });
            }
            return Ok(Self::List {
                refs_node: node,
                col_type: ty,
                nullable,
                default_val: default_value(column),
            });
        }

        if ty == column_types::LINK {
            let target_table = link_target(table_number, column)?;
            let target_index = shared.tables[target_table].key_index(&shared.realm)?;
            return Ok(Self::Link {
                payload: node.payload,
                width: node.width(),
                target_table,
                target_index,
                mmap,
            });
        }

        Self::prepare_scalar_node(node, ty, nullable)
    }

    /// Prepare a decoder directly for a typed value leaf node (used by both
    /// cluster leaf columns and list leaves).
    fn prepare_scalar_node(
        node: NodeView<'a>,
        ty: u8,
        nullable: bool,
    ) -> crate::RealmResult<Self> {
        Ok(match ty {
            column_types::INT => {
                let width = node.width();
                if nullable {
                    let null_sentinel = read_signed(node.payload, width, 0)?;
                    Self::IntNullable {
                        payload: node.payload,
                        width,
                        null_sentinel,
                    }
                } else {
                    Self::Int {
                        payload: node.payload,
                        width,
                    }
                }
            }
            column_types::BOOL => Self::Bool {
                payload: node.payload,
                width: node.width(),
                nullable,
            },
            column_types::FLOAT => {
                let width = node.width() as usize;
                if !matches!(width, 0 | 4 | 8) {
                    return Err(crate::RealmFileError::InvalidRealmFile {
                        reason: format!("invalid width {width} for float column"),
                    });
                }
                Self::Float {
                    payload: node.payload,
                    width,
                    nullable,
                }
            }
            column_types::DOUBLE => {
                let width = node.width() as usize;
                if !matches!(width, 0 | 4 | 8) {
                    return Err(crate::RealmFileError::InvalidRealmFile {
                        reason: format!("invalid width {width} for double column"),
                    });
                }
                Self::Double {
                    payload: node.payload,
                    width,
                    nullable,
                }
            }
            column_types::STRING => {
                if !node.header.has_refs() {
                    let width = node.width() as usize;
                    if width == 0 {
                        Self::Default(Value::None)
                    } else {
                        Self::ShortString {
                            payload: node.payload,
                            width,
                        }
                    }
                } else if !node.header.context_flag() {
                    let (offsets_payload, offsets_width, blobs_payload, nulls) =
                        parse_small_blobs(node)?;
                    Self::SmallBlobString {
                        offsets_payload,
                        offsets_width,
                        blobs_payload,
                        nulls,
                    }
                } else {
                    Self::BigBlobString { node }
                }
            }
            column_types::BINARY => {
                if !node.header.has_refs() {
                    return Err(crate::RealmFileError::InvalidRealmFile {
                        reason: "blob array without refs".to_string(),
                    });
                }
                if !node.header.context_flag() {
                    let (offsets_payload, offsets_width, blobs_payload, nulls) =
                        parse_small_blobs(node)?;
                    Self::SmallBlobBinary {
                        offsets_payload,
                        offsets_width,
                        blobs_payload,
                        nulls,
                    }
                } else {
                    Self::BigBlobBinary { node }
                }
            }
            column_types::TIMESTAMP => {
                let seconds_node = node.get_node(0)?.ok_or_else(|| {
                    crate::RealmFileError::InvalidRealmFile {
                        reason: "timestamp array missing seconds node".to_string(),
                    }
                })?;
                let nanos_node = node.get_node(1)?.ok_or_else(|| {
                    crate::RealmFileError::InvalidRealmFile {
                        reason: "timestamp array missing nanos node".to_string(),
                    }
                })?;
                let sec_width = seconds_node.width();
                let sec_null = read_signed(seconds_node.payload, sec_width, 0)?;
                Self::Timestamp {
                    sec_payload: seconds_node.payload,
                    sec_width,
                    sec_null,
                    nano_payload: nanos_node.payload,
                    nano_width: nanos_node.width(),
                }
            }
            column_types::OBJECT_ID => {
                if node.width() == 0 {
                    Self::Default(Value::None)
                } else {
                    let count = fixed_bytes_count(node.payload.len(), 12);
                    Self::ObjectId {
                        payload: node.payload,
                        count,
                    }
                }
            }
            column_types::UUID => {
                if node.width() == 0 {
                    Self::Default(Value::None)
                } else {
                    let count = fixed_bytes_count(node.payload.len(), 16);
                    Self::Uuid {
                        payload: node.payload,
                        count,
                    }
                }
            }
            column_types::MIXED => Self::Mixed { node },
            column_types::BACKLINK | column_types::LINK_LIST => Self::Default(Value::None),
            other => {
                return Err(crate::RealmFileError::Unsupported {
                    reason: format!(
                        "column type {other} is not supported in the modern format reader"
                    ),
                });
            }
        })
    }

    #[inline]
    pub(crate) fn decode(&self, index: usize) -> crate::RealmResult<Value> {
        Ok(match self {
            Self::Default(v) => v.clone(),
            Self::Int { payload, width } => Value::Int(read_signed(payload, *width, index)?),
            Self::IntNullable {
                payload,
                width,
                null_sentinel,
            } => {
                let value = read_signed(payload, *width, index + 1)?;
                if value == *null_sentinel {
                    Value::None
                } else {
                    Value::Int(value)
                }
            }
            Self::Bool {
                payload,
                width,
                nullable,
            } => {
                let raw = read_array_value(payload, *width, index);
                if *nullable && raw == 3 {
                    Value::None
                } else {
                    Value::Bool(raw != 0)
                }
            }
            Self::Float {
                payload,
                width,
                nullable,
            } => {
                let value = match *width {
                    0 => 0.0,
                    4 => f32::from_le_bytes(payload[index * 4..index * 4 + 4].try_into().unwrap()),
                    8 => f32::from_le_bytes(payload[index * 8..index * 8 + 4].try_into().unwrap()),
                    _ => unreachable!(),
                };
                if *nullable && value.is_nan() {
                    Value::None
                } else {
                    Value::Float(value)
                }
            }
            Self::Double {
                payload,
                width,
                nullable,
            } => {
                let value = match *width {
                    0 => 0.0,
                    4 => f64::from(f32::from_le_bytes(
                        payload[index * 4..index * 4 + 4].try_into().unwrap(),
                    )),
                    8 => f64::from_le_bytes(payload[index * 8..index * 8 + 8].try_into().unwrap()),
                    _ => unreachable!(),
                };
                if *nullable && value.is_nan() {
                    Value::None
                } else {
                    Value::Double(value)
                }
            }
            Self::ShortString { payload, width } => {
                match decode_short_string_from_payload(payload, *width, index) {
                    Some(s) => Value::String(s),
                    None => Value::None,
                }
            }
            Self::SmallBlobString {
                offsets_payload,
                offsets_width,
                blobs_payload,
                nulls,
            } => {
                let Some(bytes) = small_blob_slice(
                    offsets_payload,
                    *offsets_width,
                    blobs_payload,
                    *nulls,
                    index,
                ) else {
                    return Ok(Value::None);
                };
                Value::String(bytes_to_string_strip_nul(bytes))
            }
            Self::BigBlobString { node } => match big_blob_slice(*node, index)? {
                Some(bytes) => Value::String(bytes_to_string_strip_nul(bytes)),
                None => Value::None,
            },
            Self::SmallBlobBinary {
                offsets_payload,
                offsets_width,
                blobs_payload,
                nulls,
            } => match small_blob_slice(
                offsets_payload,
                *offsets_width,
                blobs_payload,
                *nulls,
                index,
            ) {
                Some(bytes) => Value::Binary(bytes.to_vec()),
                None => Value::None,
            },
            Self::BigBlobBinary { node } => match big_blob_slice(*node, index)? {
                Some(bytes) => Value::Binary(bytes.to_vec()),
                None => Value::None,
            },
            Self::Timestamp {
                sec_payload,
                sec_width,
                sec_null,
                nano_payload,
                nano_width,
            } => {
                let seconds = read_signed(sec_payload, *sec_width, index + 1)?;
                if seconds == *sec_null {
                    return Ok(Value::None);
                }
                let nanos = read_signed(nano_payload, *nano_width, index)?;
                match chrono::Utc
                    .timestamp_opt(seconds, nanos.unsigned_abs() as u32)
                    .earliest()
                {
                    Some(ts) => Value::Timestamp(ts),
                    None => Value::None,
                }
            }
            Self::ObjectId { payload, count } => {
                match decode_fixed_array::<12>(payload, *count, index)? {
                    Some(arr) => Value::ObjectId(arr),
                    None => Value::None,
                }
            }
            Self::Uuid { payload, count } => {
                match decode_fixed_array::<16>(payload, *count, index)? {
                    Some(arr) => Value::Uuid(arr),
                    None => Value::None,
                }
            }
            Self::Link {
                payload,
                width,
                target_table,
                target_index,
                mmap,
            } => {
                let raw = read_array_value(payload, *width, index);
                if raw == 0 {
                    return Ok(Value::None);
                }
                let obj_key = raw as i64 - 1;
                match target_index.lookup(mmap, obj_key) {
                    Some(row_number) => Value::Link(Link {
                        target_table_number: *target_table,
                        row_number,
                    }),
                    None => Value::None,
                }
            }
            Self::LinkList {
                refs_node,
                target_table,
                target_index,
            } => decode_link_list_from_refs(*refs_node, index, *target_table, target_index)?,
            Self::List {
                refs_node,
                col_type,
                nullable,
                default_val,
            } => decode_value_list_from_refs(*refs_node, index, *col_type, *nullable, default_val)?,
            Self::Mixed { node } => decode_mixed_node(*node, index)?.unwrap_or(Value::None),
        })
    }
}

/// Decode the value of a column for the object at `index` within `leaf_node`
/// (the parsed cluster leaf).
///
/// Note that a leaf in the compact form still carries column slots; only its
/// object keys are implicit.
#[inline]
pub(crate) fn decode_value(
    shared: &GroupSharedInfo,
    table_number: usize,
    leaf_node: NodeView<'_>,
    column: &SpecColumn,
    index: usize,
) -> crate::RealmResult<Value> {
    let Some(ref_) = column_ref(leaf_node, column.col_key.index()) else {
        return Ok(default_value(column));
    };

    let mmap = shared.realm.bytes();
    let node = NodeView::from_ref(mmap, ref_)?;
    let ty = column.col_key.column_type();
    let nullable = column.col_key.is_nullable();

    if column.col_key.is_list() {
        if ty == column_types::LINK {
            let target_table = link_target(table_number, column)?;
            let target_index = shared.tables[target_table].key_index(&shared.realm)?;
            return decode_link_list_from_refs(node, index, target_table, target_index);
        }
        return decode_value_list_from_refs(node, index, ty, nullable, &default_value(column));
    }

    let value = match ty {
        column_types::INT => decode_int_node(node, index, nullable)?.map(Value::Int),
        column_types::BOOL => decode_bool_node(node, index, nullable).map(Value::Bool),
        column_types::STRING => decode_string_node(node, index)?.map(Value::String),
        column_types::BINARY => decode_blob_slice(node, index)?.map(|b| Value::Binary(b.to_vec())),
        column_types::TIMESTAMP => decode_timestamp_node(node, index)?.map(Value::Timestamp),
        column_types::FLOAT => decode_float_node(node, index, nullable)?.map(Value::Float),
        column_types::DOUBLE => decode_double_node(node, index, nullable)?.map(Value::Double),
        column_types::OBJECT_ID => decode_fixed_node::<12>(node, index)?.map(Value::ObjectId),
        column_types::UUID => decode_fixed_node::<16>(node, index)?.map(Value::Uuid),
        column_types::LINK => {
            decode_link_node(shared, table_number, column, node, index)?.map(Value::Link)
        }
        column_types::MIXED => decode_mixed_node(node, index)?,
        // Backlink columns are not exposed as row values.
        column_types::BACKLINK | column_types::LINK_LIST => None,
        other => {
            return Err(crate::RealmFileError::Unsupported {
                reason: format!("column type {other} is not supported in the modern format reader"),
            });
        }
    };

    Ok(value.unwrap_or(Value::None))
}

#[inline(always)]
fn decode_int_node(
    node: NodeView<'_>,
    index: usize,
    nullable: bool,
) -> crate::RealmResult<Option<i64>> {
    let payload = node.payload;
    let width = node.width();

    if nullable {
        let value = read_signed(payload, width, index + 1)?;
        let null = read_signed(payload, width, 0)?;
        Ok(if value == null { None } else { Some(value) })
    } else {
        Ok(Some(read_signed(payload, width, index)?))
    }
}

#[inline(always)]
fn decode_bool_node(node: NodeView<'_>, index: usize, nullable: bool) -> Option<bool> {
    let raw = node.get(index);
    if nullable && raw == 3 {
        return None;
    }
    Some(raw != 0)
}

#[inline(always)]
fn decode_float_node(
    node: NodeView<'_>,
    index: usize,
    nullable: bool,
) -> crate::RealmResult<Option<f32>> {
    let width = node.width() as usize;
    let payload = node.payload;

    let value = match width {
        0 => 0.0,
        4 => f32::from_le_bytes(payload[index * 4..index * 4 + 4].try_into().unwrap()),
        8 => f32::from_le_bytes(payload[index * 8..index * 8 + 4].try_into().unwrap()),
        _ => {
            return Err(crate::RealmFileError::InvalidRealmFile {
                reason: format!("invalid width {width} for float column"),
            });
        }
    };

    if nullable && value.is_nan() {
        return Ok(None);
    }
    Ok(Some(value))
}

#[inline(always)]
fn decode_double_node(
    node: NodeView<'_>,
    index: usize,
    nullable: bool,
) -> crate::RealmResult<Option<f64>> {
    let width = node.width() as usize;
    let payload = node.payload;

    let value = match width {
        0 => 0.0,
        4 => f64::from(f32::from_le_bytes(
            payload[index * 4..index * 4 + 4].try_into().unwrap(),
        )),
        8 => f64::from_le_bytes(payload[index * 8..index * 8 + 8].try_into().unwrap()),
        _ => {
            return Err(crate::RealmFileError::InvalidRealmFile {
                reason: format!("invalid width {width} for double column"),
            });
        }
    };

    if nullable && value.is_nan() {
        return Ok(None);
    }
    Ok(Some(value))
}

#[inline(always)]
fn bytes_to_string_strip_nul(bytes: &[u8]) -> String {
    let bytes = bytes.strip_suffix(b"\0").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// Decode a string directly from mmap bytes without intermediate `Vec<u8>`.
#[inline]
fn decode_string_node(node: NodeView<'_>, index: usize) -> crate::RealmResult<Option<String>> {
    if !node.header.has_refs() {
        let width = node.width() as usize;
        if width == 0 {
            return Ok(None);
        }
        return Ok(decode_short_string_from_payload(node.payload, width, index));
    }

    Ok(decode_blob_slice(node, index)?.map(bytes_to_string_strip_nul))
}

#[inline(always)]
fn decode_short_string_from_payload(payload: &[u8], width: usize, index: usize) -> Option<String> {
    let element = &payload[index * width..(index + 1) * width];
    let zeros = element[width - 1] as usize;
    if zeros == width {
        return None; // Null.
    }

    Some(String::from_utf8_lossy(&element[..width - 1 - zeros]).into_owned())
}

#[inline]
fn parse_small_blobs<'a>(
    node: NodeView<'a>,
) -> crate::RealmResult<(&'a [u8], u8, &'a [u8], Option<(&'a [u8], u8)>)> {
    let offsets = node
        .get_node(0)?
        .ok_or_else(|| crate::RealmFileError::InvalidRealmFile {
            reason: "small blobs array missing offsets".to_string(),
        })?;
    let blobs = node
        .get_node(1)?
        .ok_or_else(|| crate::RealmFileError::InvalidRealmFile {
            reason: "small blobs array missing blobs".to_string(),
        })?;
    let nulls = if node.size() > 2 {
        node.get_node(2)?.map(|n| (n.payload, n.width()))
    } else {
        None
    };
    Ok((offsets.payload, offsets.width(), blobs.payload, nulls))
}

#[inline(always)]
fn small_blob_slice<'a>(
    offsets_payload: &'a [u8],
    offsets_width: u8,
    blobs_payload: &'a [u8],
    nulls: Option<(&'a [u8], u8)>,
    index: usize,
) -> Option<&'a [u8]> {
    if let Some((nulls_payload, nulls_width)) = nulls {
        if read_array_value(nulls_payload, nulls_width, index) == 1 {
            return None;
        }
    }

    let begin = if index == 0 {
        0
    } else {
        read_array_value(offsets_payload, offsets_width, index - 1) as usize
    };
    let end = read_array_value(offsets_payload, offsets_width, index) as usize;
    Some(&blobs_payload[begin..end])
}

#[inline]
fn big_blob_slice<'a>(node: NodeView<'a>, index: usize) -> crate::RealmResult<Option<&'a [u8]>> {
    let Some(blob_ref) = node.get_ref(index) else {
        return Ok(None);
    };
    let blob = NodeView::from_ref(node.mmap, blob_ref)?;
    if blob.header.context_flag() {
        return Ok(None);
    }
    Ok(Some(blob.payload))
}

/// Borrow a slice of an entry from a small-blobs or big-blobs array with zero
/// intermediate allocation.
#[inline]
fn decode_blob_slice<'a>(node: NodeView<'a>, index: usize) -> crate::RealmResult<Option<&'a [u8]>> {
    if !node.header.has_refs() {
        return Err(crate::RealmFileError::InvalidRealmFile {
            reason: "blob array without refs".to_string(),
        });
    }

    if !node.header.context_flag() {
        let (offsets_payload, offsets_width, blobs_payload, nulls) = parse_small_blobs(node)?;
        return Ok(small_blob_slice(
            offsets_payload,
            offsets_width,
            blobs_payload,
            nulls,
            index,
        ));
    }

    big_blob_slice(node, index)
}

/// Decode a timestamp: an array with an `ArrayIntNull` of seconds in slot 0
/// and an integer array of nanoseconds in slot 1.
#[inline]
fn decode_timestamp_node(
    node: NodeView<'_>,
    index: usize,
) -> crate::RealmResult<Option<chrono::DateTime<chrono::Utc>>> {
    let seconds_node = node
        .get_node(0)?
        .ok_or_else(|| crate::RealmFileError::InvalidRealmFile {
            reason: "timestamp array missing seconds node".to_string(),
        })?;
    let Some(seconds) = decode_int_node(seconds_node, index, true)? else {
        return Ok(None);
    };

    let nanos_node = node
        .get_node(1)?
        .ok_or_else(|| crate::RealmFileError::InvalidRealmFile {
            reason: "timestamp array missing nanos node".to_string(),
        })?;
    let nanos = read_signed(nanos_node.payload, nanos_node.width(), index)?;

    Ok(chrono::Utc
        .timestamp_opt(seconds, nanos.unsigned_abs() as u32)
        .earliest())
}

#[inline(always)]
fn link_target(table_number: usize, column: &SpecColumn) -> crate::RealmResult<usize> {
    column
        .link_target
        .ok_or_else(|| crate::RealmFileError::InvalidRealmFile {
            reason: format!(
                "no link target found for column key {} in table {table_number}",
                column.col_key.index()
            ),
        })
}

/// Decode a single link: an integer array holding the target object key plus
/// one, with zero representing a null link.
#[inline]
fn decode_link_node(
    shared: &GroupSharedInfo,
    table_number: usize,
    column: &SpecColumn,
    node: NodeView<'_>,
    index: usize,
) -> crate::RealmResult<Option<Link>> {
    let raw = node.get(index);
    if raw == 0 {
        return Ok(None); // Null link (stored as key + 1).
    }
    let obj_key = raw as i64 - 1;
    let target_table_number = link_target(table_number, column)?;
    let target_index = shared.tables[target_table_number].key_index(&shared.realm)?;

    Ok(target_index
        .lookup(shared.realm.bytes(), obj_key)
        .map(|row_number| Link {
            target_table_number,
            row_number,
        }))
}

/// Decode a link list collection directly into `Value::LinkList` without
/// intermediate `Vec<Value>` or per-element header re-parsing.
fn decode_link_list_from_refs(
    refs_node: NodeView<'_>,
    object_index: usize,
    target_table: usize,
    target_index: &KeyRowIndex,
) -> crate::RealmResult<Value> {
    if object_index >= refs_node.size() {
        return Ok(Value::LinkList(Vec::new()));
    }
    let Some(list_root_ref) = refs_node.get_ref(object_index) else {
        return Ok(Value::LinkList(Vec::new()));
    };

    let mmap = refs_node.mmap;
    let root_node = NodeView::from_ref(mmap, list_root_ref)?;

    if !root_node.header.is_inner_bptree() {
        // Fast path: single-leaf link list (avoids Vec<RealmRef> allocation).
        let count = root_node.size();
        let mut links = Vec::with_capacity(count);
        append_link_leaf(root_node, target_table, target_index, &mut links)?;
        return Ok(Value::LinkList(links));
    }

    let mut leaf_refs = Vec::new();
    collect_btree_leaves(mmap, list_root_ref, &mut leaf_refs)?;
    let mut links = Vec::new();
    for leaf_ref in leaf_refs {
        let leaf = NodeView::from_ref(mmap, leaf_ref)?;
        links.reserve(leaf.size());
        append_link_leaf(leaf, target_table, target_index, &mut links)?;
    }
    Ok(Value::LinkList(links))
}

#[inline]
fn append_link_leaf(
    leaf: NodeView<'_>,
    target_table: usize,
    target_index: &KeyRowIndex,
    out: &mut Vec<Link>,
) -> crate::RealmResult<()> {
    let payload = leaf.payload;
    let width = leaf.width();
    let count = leaf.size();
    let mmap = leaf.mmap;

    // In a `BPlusTree<ObjKey>` (a link list) the keys are stored unadjusted,
    // unlike cluster leaves where they are stored as key + 1. Null is -1.
    for i in 0..count {
        let raw = read_signed(payload, width, i)?;
        if raw != -1 {
            if let Some(row_number) = target_index.lookup(mmap, raw) {
                out.push(Link {
                    target_table_number: target_table,
                    row_number,
                });
            }
        }
    }
    Ok(())
}

/// Decode a non-link list collection, preparing one [`LeafColumnDecoder`] per
/// list leaf instead of re-parsing the leaf on every element.
fn decode_value_list_from_refs(
    refs_node: NodeView<'_>,
    object_index: usize,
    ty: u8,
    nullable: bool,
    default_val: &Value,
) -> crate::RealmResult<Value> {
    if object_index >= refs_node.size() {
        return Ok(default_val.clone());
    }
    let Some(list_root_ref) = refs_node.get_ref(object_index) else {
        return Ok(default_val.clone());
    };

    let mmap = refs_node.mmap;
    let root_node = NodeView::from_ref(mmap, list_root_ref)?;

    if !root_node.header.is_inner_bptree() {
        let count = element_count(root_node, ty, nullable)?;
        let decoder = LeafColumnDecoder::prepare_scalar_node(root_node, ty, nullable)?;
        let mut values = Vec::with_capacity(count);
        for i in 0..count {
            values.push(decoder.decode(i)?);
        }
        return Ok(Value::List(values));
    }

    let mut leaf_refs = Vec::new();
    collect_btree_leaves(mmap, list_root_ref, &mut leaf_refs)?;
    let mut values = Vec::new();
    for leaf_ref in leaf_refs {
        let leaf = NodeView::from_ref(mmap, leaf_ref)?;
        let count = element_count(leaf, ty, nullable)?;
        let decoder = LeafColumnDecoder::prepare_scalar_node(leaf, ty, nullable)?;
        values.reserve(count);
        for i in 0..count {
            values.push(decoder.decode(i)?);
        }
    }
    Ok(Value::List(values))
}

/// Collect the leaf refs of a classic B+Tree, in element order.
fn collect_btree_leaves(
    mmap: &[u8],
    root: RealmRef,
    leaves: &mut Vec<RealmRef>,
) -> crate::RealmResult<()> {
    let node = NodeView::from_ref(mmap, root)?;

    if !node.header.is_inner_bptree() {
        leaves.push(root);
        return Ok(());
    }

    let child_count = node.size().saturating_sub(2);
    for slot in 1..=child_count {
        if let Some(child) = node.get_ref(slot) {
            collect_btree_leaves(mmap, child, leaves)?;
        }
    }
    Ok(())
}

/// Determine the number of elements in a typed leaf array of a list.
fn element_count(node: NodeView<'_>, ty: u8, nullable: bool) -> crate::RealmResult<usize> {
    let count = match ty {
        // Nullable int arrays hold the null sentinel in slot 0.
        column_types::INT if nullable => node.size().saturating_sub(1),
        column_types::TIMESTAMP => {
            let seconds = node
                .get_node(0)?
                .ok_or_else(|| crate::RealmFileError::InvalidRealmFile {
                    reason: "timestamp list leaf missing seconds node".to_string(),
                })?;
            seconds.size().saturating_sub(1)
        }
        column_types::STRING | column_types::BINARY => {
            if node.header.has_refs() {
                if node.header.context_flag() {
                    node.size()
                } else {
                    let offsets = node
                        .get_node(0)?
                        .ok_or_else(|| crate::RealmFileError::InvalidRealmFile {
                            reason: "small blobs list leaf missing offsets node".to_string(),
                        })?;
                    offsets.size()
                }
            } else {
                node.size()
            }
        }
        column_types::OBJECT_ID | column_types::UUID => {
            let element_size = if ty == column_types::OBJECT_ID { 12 } else { 16 };
            fixed_bytes_count(node.payload.len(), element_size)
        }
        _ => node.size(),
    };

    Ok(count)
}

#[inline(always)]
fn fixed_bytes_count(payload_len: usize, element_size: usize) -> usize {
    if payload_len == 0 {
        0
    } else {
        let block_size = element_size * 8 + 1;
        (payload_len - payload_len.div_ceil(block_size)) / element_size
    }
}

/// Decode a fixed-size element directly onto the stack (`[u8; 12]` for
/// ObjectId, `[u8; 16]` for UUID) with zero heap allocation.
#[inline(always)]
fn decode_fixed_array<const N: usize>(
    payload: &[u8],
    count: usize,
    index: usize,
) -> crate::RealmResult<Option<[u8; N]>> {
    if index >= count {
        return Err(crate::RealmFileError::InvalidRealmFile {
            reason: format!("index {index} out of bounds ({count} elements)"),
        });
    }

    let block_size = N * 8 + 1;
    let block = index / 8;
    let in_block = index % 8;
    let base = block * block_size;

    // Each block starts with a byte of null markers, followed by eight elements.
    if payload[base] & (1 << in_block) != 0 {
        return Ok(None);
    }

    let begin = base + 1 + in_block * N;
    let mut out = [0u8; N];
    out.copy_from_slice(&payload[begin..begin + N]);
    Ok(Some(out))
}

#[inline]
fn decode_fixed_node<const N: usize>(
    node: NodeView<'_>,
    index: usize,
) -> crate::RealmResult<Option<[u8; N]>> {
    if node.width() == 0 {
        return Ok(None);
    }
    let count = fixed_bytes_count(node.payload.len(), N);
    decode_fixed_array::<N>(node.payload, count, index)
}

/// Decode a `Mixed` column: an array with a composite integer array in slot 0
/// and payload arrays in slots 1 (ints), 2 (int pairs), 3 (strings), and
/// 4 (refs).
fn decode_mixed_node(node: NodeView<'_>, index: usize) -> crate::RealmResult<Option<Value>> {
    const TYPE_MASK: i64 = 0b11111;
    const PAYLOAD_FLAG: i64 = 0b11100000;
    const DATA_SHIFT: i64 = 8;

    let composite = node
        .get_node(0)?
        .ok_or_else(|| crate::RealmFileError::InvalidRealmFile {
            reason: "mixed array missing composite node".to_string(),
        })?;
    let raw = composite.get(index) as i64;

    if raw == 0 {
        return Ok(None);
    }

    let int_val = raw >> DATA_SHIFT;
    let payload_ndx = int_val as usize;
    let indirect = raw & PAYLOAD_FLAG != 0;
    let ty = (raw & TYPE_MASK) - 1;

    let value = match ty {
        0 => {
            if indirect {
                let ints = node.get_node(1)?.unwrap();
                Value::Int(read_signed(ints.payload, ints.width(), payload_ndx)?)
            } else {
                Value::Int(int_val)
            }
        }
        1 => Value::Bool(int_val != 0),
        2 => {
            let strings = node.get_node(3)?.unwrap();
            let bytes = decode_blob_slice(strings, payload_ndx)?.unwrap_or(&[]);
            Value::String(String::from_utf8_lossy(bytes).into_owned())
        }
        4 => {
            let strings = node.get_node(3)?.unwrap();
            Value::Binary(
                decode_blob_slice(strings, payload_ndx)?
                    .map(|b| b.to_vec())
                    .unwrap_or_default(),
            )
        }
        8 => {
            let pairs = node.get_node(2)?.unwrap();
            let w = pairs.width();
            let seconds = read_signed(pairs.payload, w, payload_ndx * 2)?;
            let nanos = read_signed(pairs.payload, w, payload_ndx * 2 + 1)?;
            chrono::Utc
                .timestamp_opt(seconds, nanos.unsigned_abs() as u32)
                .earliest()
                .map_or(Value::None, Value::Timestamp)
        }
        9 | 10 => {
            let ints = node.get_node(1)?.unwrap();
            let bits = read_array_value(ints.payload, ints.width(), payload_ndx);
            if ty == 9 {
                Value::Float(f32::from_bits(bits as u32))
            } else {
                Value::Double(f64::from_bits(bits))
            }
        }
        other => {
            return Err(crate::RealmFileError::Unsupported {
                reason: format!("mixed sub-type {other} is not supported"),
            });
        }
    };

    Ok(Some(value))
}

/// Read a value from a bits-packed integer array with realm-core's sign
/// convention: widths of 1, 2, and 4 bits are unsigned, wider widths are
/// sign-extended.
#[inline(always)]
pub(crate) fn read_signed(payload: &[u8], width: u8, index: usize) -> crate::RealmResult<i64> {
    let raw = read_array_value(payload, width, index);
    Ok(match width {
        0 => 0,
        1 | 2 | 4 => raw as i64,
        8 => raw as u8 as i8 as i64,
        16 => raw as u16 as i16 as i64,
        32 => raw as u32 as i32 as i64,
        64 => raw as i64,
        _ => {
            return Err(crate::RealmFileError::InvalidRealmFile {
                reason: format!("invalid width {width} for integer array"),
            });
        }
    })
}
