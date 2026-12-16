//! Parsing of modern table specs.
//!
//! A spec is an array with the column types in slot 0, the column names in
//! slot 1, the attributes in slot 2, and the column keys in slot 5. All
//! arrays are indexed by spec index; the column keys provide the mapping to
//! the cluster leaf slots.

use std::sync::Arc;

use tracing::instrument;

use crate::array::{Array, ArrayStringShort, IntegerArray, RealmRef};
use crate::cluster::ColKey;
use crate::realm::Realm;
use crate::traits::{ArrayLike, Node};

/// A column within a modern table spec.
#[derive(Debug, Clone)]
pub(crate) struct SpecColumn {
    pub(crate) name: Option<String>,
    pub(crate) col_key: ColKey,
    /// Target table number for link / link-list columns, resolved once when
    /// building [`crate::cluster::GroupSharedInfo`].
    pub(crate) link_target: Option<usize>,
}

/// The spec of a modern table.
#[derive(Debug)]
pub(crate) struct Spec {
    pub(crate) columns: Vec<SpecColumn>,
}

impl Spec {
    /// Parse the spec rooted at the given ref.
    ///
    /// The types array may contain vacant slots for removed columns; those
    /// slots have no column key and are dropped.
    #[instrument(level = "debug", skip(realm))]
    pub(crate) fn parse(realm: Arc<Realm>, spec_ref: RealmRef) -> crate::RealmResult<Self> {
        let spec_array = Array::from_ref(Arc::clone(&realm), spec_ref)?;
        let size = spec_array.size();

        let types: Vec<i64> = if size > 0 {
            let array: IntegerArray = spec_array.get_node(0)?.unwrap();
            <IntegerArray as ArrayLike<i64>>::get_all(&array)?
        } else {
            Vec::new()
        };
        let names: Vec<Option<String>> = if size > 1 {
            let array: ArrayStringShort = spec_array.get_node(1)?.unwrap();
            <ArrayStringShort as ArrayLike<Option<String>>>::get_all(&array)?
        } else {
            Vec::new()
        };
        let attrs: Vec<u64> = if size > 2 {
            let array: IntegerArray = spec_array.get_node(2)?.unwrap();
            <IntegerArray as ArrayLike<u64>>::get_all(&array)?
        } else {
            Vec::new()
        };
        let col_keys: Vec<u64> = if size > 5 {
            let array: IntegerArray = spec_array.get_node(5)?.unwrap();
            <IntegerArray as ArrayLike<u64>>::get_all(&array)?
        } else {
            Vec::new()
        };

        let count = types.len().max(names.len()).max(col_keys.len());
        let mut columns = Vec::with_capacity(count);

        for i in 0..count {
            // Core's own tables (such as `metadata`) may store a zero column
            // key. That is a valid key referring to slot 0; reconstruct the
            // type and attributes from the spec arrays in that case.
            let col_key = match col_keys.get(i).copied().unwrap_or(0) {
                0 => {
                    let ty = types.get(i).copied().unwrap_or(0) as u64 & 0xFFFF;
                    let attr = attrs.get(i).copied().unwrap_or(0);
                    ty | (attr << 22)
                }
                value => value,
            };

            columns.push(SpecColumn {
                name: names.get(i).cloned().flatten(),
                col_key: ColKey::new(col_key),
                link_target: None,
            });
        }

        Ok(Self { columns })
    }
}
