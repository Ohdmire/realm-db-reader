use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Debug;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;

use crate::value::{Backlink, Value};

/// Fast non-cryptographic FNV-1a hasher for internal table/column lookups.
#[derive(Default, Clone, Copy)]
pub(crate) struct FastBuildHasher;

pub(crate) struct FastHasher(u64);

impl BuildHasher for FastBuildHasher {
    type Hasher = FastHasher;

    #[inline(always)]
    fn build_hasher(&self) -> Self::Hasher {
        FastHasher(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for FastHasher {
    #[inline(always)]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline(always)]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        self.0 = h;
    }

    #[inline(always)]
    fn write_usize(&mut self, i: usize) {
        self.0 = (self.0 ^ i as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline(always)]
    fn write_i64(&mut self, i: i64) {
        self.0 = (self.0 ^ i as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

/// Column name layout shared across all [`Row`] instances of a table.
///
/// Sharing the schema avoids allocating column-name strings and a `HashMap`
/// per row, and makes [`Row::into_owned`] an O(1) zero-allocation operation.
#[derive(Debug)]
pub(crate) struct RowSchema {
    names: Vec<Cow<'static, str>>,
    /// Populated only for tables with more than 6 columns; smaller schemas use
    /// a linear scan over `names`, which is faster and more cache-friendly.
    index: Option<HashMap<String, usize, FastBuildHasher>>,
}

impl RowSchema {
    const LINEAR_SCAN_THRESHOLD: usize = 6;

    pub(crate) fn new(names: Vec<String>) -> Self {
        let cow_names: Vec<Cow<'static, str>> = names.into_iter().map(Cow::Owned).collect();
        let index = if cow_names.len() > Self::LINEAR_SCAN_THRESHOLD {
            let mut map =
                HashMap::with_capacity_and_hasher(cow_names.len(), FastBuildHasher);
            // Insert in reverse so earlier columns take precedence if names collide.
            for (i, name) in cow_names.iter().enumerate().rev() {
                map.insert(name.as_ref().to_owned(), i);
            }
            Some(map)
        } else {
            None
        };
        Self {
            names: cow_names,
            index,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.names.len()
    }

    #[inline]
    pub(crate) fn index_of(&self, column_name: &str) -> Option<usize> {
        if let Some(index) = &self.index {
            index.get(column_name).copied()
        } else {
            self.names.iter().position(|n| n.as_ref() == column_name)
        }
    }
}

/// Reference to a table's [`RowSchema`]: borrowed (zero atomic refcount ops)
/// while tied to a [`Table`](crate::Table), promoted to `Owned` on
/// [`Row::into_owned`].
#[derive(Clone)]
enum RowSchemaRef<'a> {
    Borrowed(&'a Arc<RowSchema>),
    Owned(Arc<RowSchema>),
}

impl RowSchemaRef<'_> {
    #[inline(always)]
    fn as_ref(&self) -> &RowSchema {
        match self {
            Self::Borrowed(arc) => arc,
            Self::Owned(arc) => arc,
        }
    }

    #[inline(always)]
    fn into_owned(self) -> RowSchemaRef<'static> {
        match self {
            Self::Borrowed(arc) => RowSchemaRef::Owned(Arc::clone(arc)),
            Self::Owned(arc) => RowSchemaRef::Owned(arc),
        }
    }
}

/// A single row in a Realm table. This allows you to either extract [`Value`]s
/// manually, or use [`realm_model!`](`crate::realm_model`) to convert them into
/// your own structs.
#[derive(Clone)]
pub struct Row<'a> {
    schema: RowSchemaRef<'a>,
    values: Vec<Option<Value>>,
    backlinks: Vec<Backlink>,
}

impl Debug for Row<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        struct Entries<'a, 'b>(&'b Row<'a>);
        impl Debug for Entries<'_, '_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_map().entries(self.0.entries()).finish()
            }
        }
        f.debug_struct("Row")
            .field("values", &Entries(self))
            .field("backlinks", &self.backlinks)
            .finish()
    }
}

impl<'a> Row<'a> {
    /// Construct a row borrowing a pre-built table [`RowSchema`], with zero
    /// per-row column-name allocation, hashing, or atomic refcount ops.
    #[inline]
    pub(crate) fn from_schema(
        schema: &'a Arc<RowSchema>,
        values: Vec<Option<Value>>,
        backlinks: Vec<Backlink>,
    ) -> Self {
        Self {
            schema: RowSchemaRef::Borrowed(schema),
            values,
            backlinks,
        }
    }

    #[cfg(test)]
    pub(crate) fn new(mut row: Vec<Value>, column_names: Vec<Cow<'a, str>>) -> Self {
        let backlinks = row
            .extract_if(.., |v| matches!(v, Value::BackLink(_)))
            .map(|v| {
                v.try_into()
                    .expect("already matched the right value variant")
            })
            .collect();

        let mut names = Vec::with_capacity(column_names.len());
        let mut values = Vec::with_capacity(column_names.len());
        for (name, value) in column_names.into_iter().zip(row.into_iter()) {
            let owned = name.into_owned();
            // Match legacy HashMap semantics: if duplicate names ever appear,
            // the earlier entry wins.
            if !names.iter().any(|existing: &String| existing == &owned) {
                names.push(owned);
                values.push(Some(value));
            }
        }

        Self {
            schema: RowSchemaRef::Owned(Arc::new(RowSchema::new(names))),
            values,
            backlinks,
        }
    }

    /// Returns an iterator over the column names and values in this row.
    #[inline]
    pub fn entries(&self) -> impl Iterator<Item = (&Cow<'a, str>, &Value)> {
        self.schema
            .as_ref()
            .names
            .iter()
            .zip(self.values.iter())
            .filter_map(|(name, value)| value.as_ref().map(|v| (name as &Cow<'a, str>, v)))
    }

    /// Returns an iterator over the values in this row.
    #[inline]
    pub fn values(&self) -> impl Iterator<Item = &Value> {
        self.values.iter().filter_map(Option::as_ref)
    }

    /// Get the value of a column by its name. Returns `None` if the column does
    /// not exist.
    #[inline]
    pub fn get(&self, column_name: &str) -> Option<&Value> {
        let idx = self.schema.as_ref().index_of(column_name)?;
        self.values.get(idx)?.as_ref()
    }

    /// Take the value of a column by its name. Returns `None` if the column
    /// does not exist. This method consumes the value, removing it from the
    /// row. It is used by [`realm_model`](crate::realm_model) to transfer the
    /// backlinks to your custom struct.
    #[inline]
    pub fn take(&mut self, column_name: &str) -> Option<Value> {
        let idx = self.schema.as_ref().index_of(column_name)?;
        self.values.get_mut(idx)?.take()
    }

    /// Returns an iterator over the [`Backlink`]s in this row.
    #[inline]
    pub fn backlinks(&self) -> impl Iterator<Item = &Backlink> {
        self.backlinks.iter()
    }

    /// Take the [`Backlink`]s in this row. This method consumes the backlinks,
    /// removing them from the row. It is used by
    /// [`realm_model`](crate::realm_model) to transfer the backlinks to your
    /// custom struct.
    #[inline]
    pub fn take_backlinks(&mut self) -> Vec<Backlink> {
        std::mem::take(&mut self.backlinks)
    }

    /// Check if the row has a field with the given name.
    #[inline]
    pub fn has_field(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
}

impl Row<'_> {
    /// Convert this row into an owned row.
    ///
    /// By default, when you [load a row](`crate::Table::get_row`), the names of
    /// the columns are borrowed from the columns in the originating table. This
    /// can be inconvenient for lifetime reasons, so this method allows you to
    /// sever that connection, by cloning the column names.
    ///
    /// Note that this is only necessary if you want to interact with the row
    /// manually. If you use [`realm_model!`](crate::realm_model), the column
    /// names are no longer used.
    #[inline]
    pub fn into_owned(self) -> Row<'static> {
        Row {
            schema: self.schema.into_owned(),
            values: self.values,
            backlinks: self.backlinks,
        }
    }
}
