//! Decoding of column values from cluster leaves for the modern file formats.
//!
//! Each column's slot in a cluster leaf either holds a ref to a typed array,
//! or zero (meaning every value in the leaf is the column's default). The
//! array type depends on the column key's type and attributes.

use std::sync::Arc;

use chrono::TimeZone;

use crate::array::{Array, RealmRef};
use crate::cluster::{GroupSharedInfo, LeafInfo, column_types, spec::SpecColumn};
use crate::realm::Realm;
use crate::traits::Node;
use crate::utils::read_array_value;
use crate::value::{Link, Value};

/// Read the raw ref stored for a column in a leaf, or `None` when the slot is
/// absent or zero (all-default).
fn column_ref(
    realm: &Arc<Realm>,
    leaf: &LeafInfo,
    col_key_index: usize,
) -> crate::RealmResult<Option<RealmRef>> {
    let leaf_array = Array::from_ref(Arc::clone(realm), leaf.ref_)?;
    let slot = col_key_index + 1;
    if slot >= leaf_array.size() {
        return Ok(None);
    }
    Ok(leaf_array.get_ref(slot))
}

/// The default value for a column, used when its leaf slot is absent or zero,
/// or when the leaf is in the compact form.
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

/// Decode the value of a column for the object at `index` within `leaf`.
///
/// Note that a leaf in the compact form still carries column slots; only its
/// object keys are implicit.
pub(crate) fn decode_value(
    shared: &Arc<GroupSharedInfo>,
    table_number: usize,
    leaf: &LeafInfo,
    column: &SpecColumn,
    index: usize,
) -> crate::RealmResult<Value> {
    let Some(ref_) = column_ref(&shared.realm, leaf, column.col_key.index())? else {
        return Ok(default_value(column));
    };

    if column.col_key.is_list() {
        return decode_list(shared, table_number, ref_, column, index);
    }

    let realm = &shared.realm;
    let ty = column.col_key.column_type();
    let nullable = column.col_key.is_nullable();

    let value = match ty {
        column_types::INT => decode_int(realm, ref_, index, nullable)?.map(Value::Int),
        column_types::BOOL => decode_bool(realm, ref_, index, nullable)?.map(Value::Bool),
        column_types::STRING => decode_string(realm, ref_, index)?.map(Value::String),
        column_types::BINARY => decode_binary(realm, ref_, index)?.map(Value::Binary),
        column_types::TIMESTAMP => decode_timestamp(realm, ref_, index)?.map(Value::Timestamp),
        column_types::FLOAT => decode_float(realm, ref_, index, nullable)?.map(Value::Float),
        column_types::DOUBLE => decode_double(realm, ref_, index, nullable)?.map(Value::Double),
        column_types::OBJECT_ID => decode_fixed_bytes(realm, ref_, index, 12)?
            .map(|b| Value::ObjectId(b.try_into().unwrap())),
        column_types::UUID => decode_fixed_bytes(realm, ref_, index, 16)?
            .map(|b| Value::Uuid(b.try_into().unwrap())),
        column_types::LINK => decode_link(shared, table_number, column, realm, ref_, index)?
            .map(Value::Link),
        column_types::MIXED => decode_mixed(realm, ref_, index)?,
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

/// Decode a signed integer, honoring the null-sentinel layout of nullable
/// integer arrays (slot 0 holds the null value, values start at slot 1).
fn decode_int(
    realm: &Arc<Realm>,
    ref_: RealmRef,
    index: usize,
    nullable: bool,
) -> crate::RealmResult<Option<i64>> {
    let array = Array::from_ref(Arc::clone(realm), ref_)?;
    let payload = array.node.payload();
    let width = array.node.header.width();

    if nullable {
        let value = read_signed(payload, width, index + 1)?;
        let null = read_signed(payload, width, 0)?;
        Ok(if value == null { None } else { Some(value) })
    } else {
        Ok(Some(read_signed(payload, width, index)?))
    }
}

fn decode_bool(
    realm: &Arc<Realm>,
    ref_: RealmRef,
    index: usize,
    nullable: bool,
) -> crate::RealmResult<Option<bool>> {
    let array = Array::from_ref(Arc::clone(realm), ref_)?;
    let raw = array.get(index);

    if nullable && raw == 3 {
        return Ok(None);
    }
    Ok(Some(raw != 0))
}

fn decode_float(
    realm: &Arc<Realm>,
    ref_: RealmRef,
    index: usize,
    nullable: bool,
) -> crate::RealmResult<Option<f32>> {
    let array = Array::from_ref(Arc::clone(realm), ref_)?;
    let width = array.node.header.width() as usize;
    let payload = array.node.payload();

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

fn decode_double(
    realm: &Arc<Realm>,
    ref_: RealmRef,
    index: usize,
    nullable: bool,
) -> crate::RealmResult<Option<f64>> {
    let array = Array::from_ref(Arc::clone(realm), ref_)?;
    let width = array.node.header.width() as usize;
    let payload = array.node.payload();

    let value = match width {
        0 => 0.0,
        4 => f64::from(f32::from_le_bytes(payload[index * 4..index * 4 + 4].try_into().unwrap())),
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

/// Decode a string. Without refs the array is an inline short-string array;
/// with refs it is either a small-blobs or big-blobs array, distinguished by
/// the context flag.
fn decode_string(
    realm: &Arc<Realm>,
    ref_: RealmRef,
    index: usize,
) -> crate::RealmResult<Option<String>> {
    let array = Array::from_ref(Arc::clone(realm), ref_)?;

    if !array.node.header.has_refs() {
        return decode_short_string(&array, index);
    }

    decode_blob(&array, index).map(|bytes| {
        bytes.map(|mut b| {
            // Strings are stored with a trailing zero byte.
            if b.last() == Some(&0) {
                b.pop();
            }
            String::from_utf8_lossy(&b).into_owned()
        })
    })
}

fn decode_short_string(
    array: &Array,
    index: usize,
) -> crate::RealmResult<Option<String>> {
    let width = array.node.header.width() as usize;
    if width == 0 {
        return Ok(None);
    }

    let payload = array.node.payload();
    let element = &payload[index * width..(index + 1) * width];
    let zeros = element[width - 1] as usize;
    if zeros == width {
        return Ok(None); // Null.
    }

    Ok(Some(
        String::from_utf8_lossy(&element[..width - 1 - zeros]).into_owned(),
    ))
}

fn decode_binary(
    realm: &Arc<Realm>,
    ref_: RealmRef,
    index: usize,
) -> crate::RealmResult<Option<Vec<u8>>> {
    let array = Array::from_ref(Arc::clone(realm), ref_)?;
    decode_blob(&array, index)
}

/// Decode an entry of a small-blobs (context flag unset) or big-blobs (context
/// flag set) array.
fn decode_blob(array: &Array, index: usize) -> crate::RealmResult<Option<Vec<u8>>> {
    if !array.node.header.has_refs() {
        return Err(crate::RealmFileError::InvalidRealmFile {
            reason: "blob array without refs".to_string(),
        });
    }

    if !array.node.header.context_flag() {
        // Small blobs: [offsets, blobs, nulls]. In the nulls array 1 means
        // null and 0 means a value.
        let offsets: Array = array.get_node(0)?.unwrap();
        let blobs = array.get_node::<crate::realm::RealmNode>(1)?.unwrap();
        let nulls: Option<Array> = if array.size() > 2 {
            array.get_node(2)?
        } else {
            None
        };

        if let Some(nulls) = &nulls {
            if nulls.get(index) == 1 {
                return Ok(None);
            }
        }

        let begin = if index == 0 {
            0
        } else {
            offsets.get(index - 1) as usize
        };
        let end = offsets.get(index) as usize;

        return Ok(Some(blobs.payload()[begin..end].to_vec()));
    }

    // Big blobs: each entry is a ref to a blob array; zero (or a blob with
    // the context flag set) means null.
    let Some(blob_ref) = array.get_ref(index) else {
        return Ok(None);
    };
    let blob = crate::realm::RealmNode::from_ref(Arc::clone(&array.node.realm), blob_ref)?;
    if blob.header.context_flag() {
        return Ok(None);
    }
    Ok(Some(blob.payload().to_vec()))
}

/// Decode a timestamp: an array with an `ArrayIntNull` of seconds in slot 0
/// and an integer array of nanoseconds in slot 1.
fn decode_timestamp(
    realm: &Arc<Realm>,
    ref_: RealmRef,
    index: usize,
) -> crate::RealmResult<Option<chrono::DateTime<chrono::Utc>>> {
    let array = Array::from_ref(Arc::clone(realm), ref_)?;
    let seconds_array: Array = array.get_node(0)?.unwrap();
    let nanos_array: Array = array.get_node(1)?.unwrap();

    // A null seconds value means a null timestamp.
    let Some(seconds) = decode_int(realm, seconds_array.node.ref_, index, true)? else {
        return Ok(None);
    };

    let nanos = read_signed(
        nanos_array.node.payload(),
        nanos_array.node.header.width(),
        index,
    )?;

    Ok(chrono::Utc.timestamp_opt(seconds, nanos.unsigned_abs() as u32).earliest())
}

/// Resolve the target table number for a link column. The table's own
/// opposite-table array (table top slot 7) stores the target table's key at
/// the link column's slot.
fn link_target(
    shared: &Arc<GroupSharedInfo>,
    table_number: usize,
    column: &SpecColumn,
) -> crate::RealmResult<usize> {
    shared.tables[table_number]
        .link_targets
        .get(&column.col_key.index())
        .copied()
        .ok_or_else(|| crate::RealmFileError::InvalidRealmFile {
            reason: format!(
                "no link target found for column key {} in table {table_number}",
                column.col_key.index()
            ),
        })
}

/// Decode a single link: an integer array holding the target object key plus
/// one, with zero representing a null link.
fn decode_link(
    shared: &Arc<GroupSharedInfo>,
    table_number: usize,
    column: &SpecColumn,
    realm: &Arc<Realm>,
    ref_: RealmRef,
    index: usize,
) -> crate::RealmResult<Option<Link>> {
    let array = Array::from_ref(Arc::clone(realm), ref_)?;
    let raw = array.get(index);
    if raw == 0 {
        return Ok(None); // Null link (stored as key + 1).
    }
    let obj_key = raw as i64 - 1;

    resolve_link(shared, table_number, column, obj_key)
}

fn resolve_link(
    shared: &Arc<GroupSharedInfo>,
    table_number: usize,
    column: &SpecColumn,
    obj_key: i64,
) -> crate::RealmResult<Option<Link>> {
    let target_table_number = link_target(shared, table_number, column)?;
    let row = shared.tables[target_table_number]
        .key_rows(&shared.realm)?
        .get(&obj_key)
        .copied();

    Ok(row.map(|row_number| Link {
        target_table_number,
        row_number,
    }))
}

/// Decode a list collection.
///
/// The column's leaf slot refs an `ArrayRef` with one entry per object in the
/// leaf (zero for an empty list). Each entry refs the root of a classic
/// B+Tree holding the elements: either a typed leaf array, or an inner node
/// with an offsets entry in slot 0 and child refs after it.
fn decode_list(
    shared: &Arc<GroupSharedInfo>,
    table_number: usize,
    refs_root: RealmRef,
    column: &SpecColumn,
    object_index: usize,
) -> crate::RealmResult<Value> {
    let realm = Arc::clone(&shared.realm);
    let refs = Array::from_ref(Arc::clone(&realm), refs_root)?;
    if object_index >= refs.size() {
        return Ok(default_value(column));
    }
    let Some(list_root) = refs.get_ref(object_index) else {
        return Ok(default_value(column)); // Empty list.
    };

    let ty = column.col_key.column_type();
    let nullable = column.col_key.is_nullable();

    let mut values = Vec::new();
    for leaf_ref in collect_btree_leaves(&realm, list_root)? {
        let count = element_count(&realm, leaf_ref, ty, nullable)?;
        for i in 0..count {
            let value = match ty {
                column_types::INT => decode_int(&realm, leaf_ref, i, nullable)?.map(Value::Int),
                column_types::BOOL => decode_bool(&realm, leaf_ref, i, nullable)?.map(Value::Bool),
                column_types::STRING => decode_string(&realm, leaf_ref, i)?.map(Value::String),
                column_types::BINARY => decode_binary(&realm, leaf_ref, i)?.map(Value::Binary),
                column_types::TIMESTAMP => decode_timestamp(&realm, leaf_ref, i)?.map(Value::Timestamp),
                column_types::FLOAT => decode_float(&realm, leaf_ref, i, nullable)?.map(Value::Float),
                column_types::DOUBLE => decode_double(&realm, leaf_ref, i, nullable)?.map(Value::Double),
                column_types::OBJECT_ID => decode_fixed_bytes(&realm, leaf_ref, i, 12)?
                    .map(|b| Value::ObjectId(b.try_into().unwrap())),
                column_types::UUID => decode_fixed_bytes(&realm, leaf_ref, i, 16)?
                    .map(|b| Value::Uuid(b.try_into().unwrap())),
                column_types::LINK => {
                    // In a `BPlusTree<ObjKey>` (a link list) the keys are
                    // stored unadjusted, unlike cluster leaves where they are
                    // stored as key + 1. Null is the key value -1.
                    let array = Array::from_ref(Arc::clone(&realm), leaf_ref)?;
                    let raw = read_signed(array.node.payload(), array.node.header.width(), i)?;
                    if raw == -1 {
                        None
                    } else {
                        Some(Value::Int(raw))
                    }
                }
                other => {
                    return Err(crate::RealmFileError::Unsupported {
                        reason: format!("list of column type {other} is not supported"),
                    });
                }
            };
            values.push(value.unwrap_or(Value::None));
        }
    }

    if ty == column_types::LINK {
        let links = values
            .into_iter()
            .filter_map(|v| match v {
                Value::Int(key) => resolve_link(shared, table_number, column, key).ok().flatten(),
                Value::None => None,
                other => unreachable!("link list element decoded as {other:?}"),
            })
            .collect();
        return Ok(Value::LinkList(links));
    }

    Ok(Value::List(values))
}

/// Collect the leaf refs of a classic B+Tree, in element order.
///
/// Inner nodes carry an offsets entry (or a tagged per-child count in the
/// compact form) in slot 0, child refs in slots 1 through size-2, and a
/// tagged total tree size in the last slot.
fn collect_btree_leaves(
    realm: &Arc<Realm>,
    root: RealmRef,
) -> crate::RealmResult<Vec<RealmRef>> {
    let node = Array::from_ref(Arc::clone(realm), root)?;

    if !node.node.header.is_inner_bptree() {
        return Ok(vec![root]);
    }

    let mut leaves = Vec::new();
    let child_count = node.size().saturating_sub(2);
    for slot in 1..=child_count {
        if let Some(child) = node.get_ref(slot) {
            leaves.extend(collect_btree_leaves(realm, child)?);
        }
    }
    Ok(leaves)
}

/// Determine the number of elements in a typed leaf array of a list.
fn element_count(
    realm: &Arc<Realm>,
    leaf_ref: RealmRef,
    ty: u8,
    nullable: bool,
) -> crate::RealmResult<usize> {
    let array = Array::from_ref(Arc::clone(realm), leaf_ref)?;

    let count = match ty {
        // Nullable int arrays hold the null sentinel in slot 0.
        column_types::INT if nullable => array.size().saturating_sub(1),
        column_types::TIMESTAMP => {
            let seconds: Array = array.get_node(0)?.unwrap();
            seconds.size().saturating_sub(1)
        }
        column_types::STRING | column_types::BINARY => {
            if array.node.header.has_refs() {
                if array.node.header.context_flag() {
                    array.size()
                } else {
                    let offsets: Array = array.get_node(0)?.unwrap();
                    offsets.size()
                }
            } else {
                array.size()
            }
        }
        column_types::OBJECT_ID | column_types::UUID => {
            let element_size = if ty == column_types::OBJECT_ID { 12 } else { 16 };
            let block_size = element_size * 8 + 1;
            let len = array.node.payload().len();
            if len == 0 {
                0
            } else {
                (len - len.div_ceil(block_size)) / element_size
            }
        }
        _ => array.size(),
    };

    Ok(count)
}

/// Decode a fixed-size element array (ObjectId: 12 bytes, UUID: 16 bytes).
///
/// The array header carries a dummy width (1); the payload holds blocks of
/// eight elements, each block followed by a byte of null markers. The
/// element count is derived from the payload length.
fn decode_fixed_bytes(
    realm: &Arc<Realm>,
    ref_: RealmRef,
    index: usize,
    element_size: usize,
) -> crate::RealmResult<Option<Vec<u8>>> {
    let array = Array::from_ref(Arc::clone(realm), ref_)?;

    if array.node.header.width() == 0 {
        return Ok(None); // Entire column null.
    }

    let block_size = element_size * 8 + 1;
    let payload = array.node.payload();
    let data_bytes = payload.len() - payload.len().div_ceil(block_size);
    let count = data_bytes / element_size;
    if index >= count {
        return Err(crate::RealmFileError::InvalidRealmFile {
            reason: format!("index {index} out of bounds ({count} elements)"),
        });
    }

    let block = index / 8;
    let in_block = index % 8;
    let base = block * block_size;

    // Each block starts with a byte of null markers, followed by eight
    // elements.
    if payload[base] & (1 << in_block) != 0 {
        return Ok(None); // Null marker.
    }

    let begin = base + 1 + in_block * element_size;
    Ok(Some(payload[begin..begin + element_size].to_vec()))
}

/// Decode a `Mixed` column: an array with a composite integer array in slot 0
/// and payload arrays in slots 1 (ints), 2 (int pairs), 3 (strings), and
/// 4 (refs).
fn decode_mixed(realm: &Arc<Realm>, ref_: RealmRef, index: usize) -> crate::RealmResult<Option<Value>> {
    const TYPE_MASK: i64 = 0b11111;
    const PAYLOAD_FLAG: i64 = 0b11100000;
    const DATA_SHIFT: i64 = 8;

    let array = Array::from_ref(Arc::clone(realm), ref_)?;
    let composite: Array = array.get_node(0)?.unwrap();
    let raw = composite.get(index) as i64;

    if raw == 0 {
        return Ok(None);
    }

    let int_val = raw >> DATA_SHIFT;
    let payload_ndx = int_val as usize;
    let indirect = raw & PAYLOAD_FLAG != 0;
    // Sub-type values follow realm-core's DataType (Int = 0, Bool = 1,
    // String = 2, Binary = 4, Timestamp = 8, Float = 9, Double = 10, ...).
    let ty = (raw & TYPE_MASK) - 1;

    let value = match ty {
        0 => {
            // Int: stored inline, or in the ints payload array when indirect.
            if indirect {
                let ints: Array = array.get_node(1)?.unwrap();
                Value::Int(read_signed(
                    ints.node.payload(),
                    ints.node.header.width(),
                    payload_ndx,
                )?)
            } else {
                Value::Int(int_val)
            }
        }
        1 => Value::Bool(int_val != 0),
        2 => {
            // String, in the strings payload array.
            let strings: Array = array.get_node(3)?.unwrap();
            let bytes = decode_blob(&strings, payload_ndx)?.unwrap_or_default();
            Value::String(String::from_utf8_lossy(&bytes).into_owned())
        }
        4 => {
            // Binary, in the strings payload array.
            let strings: Array = array.get_node(3)?.unwrap();
            Value::Binary(decode_blob(&strings, payload_ndx)?.unwrap_or_default())
        }
        8 => {
            // Timestamp, as a pair of ints.
            let pairs: Array = array.get_node(2)?.unwrap();
            let seconds = read_signed(pairs.node.payload(), pairs.node.header.width(), payload_ndx * 2)?;
            let nanos = read_signed(
                pairs.node.payload(),
                pairs.node.header.width(),
                payload_ndx * 2 + 1,
            )?;
            chrono::Utc
                .timestamp_opt(seconds, nanos.unsigned_abs() as u32)
                .earliest()
                .map_or(Value::None, Value::Timestamp)
        }
        9 | 10 => {
            // Float/double, bit-punned through the ints payload array.
            let ints: Array = array.get_node(1)?.unwrap();
            let bits = read_array_value(ints.node.payload(), ints.node.header.width(), payload_ndx);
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
pub(crate) fn read_signed(payload: &[u8], width: u8, index: usize) -> crate::RealmResult<i64> {
    let raw = read_array_value(payload, width, index);
    Ok(match width {
        0 => 0, // Zero-width arrays hold only zeroes.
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
