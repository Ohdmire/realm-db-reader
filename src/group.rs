use tracing::instrument;

use crate::array::{Array, IntegerArray};
use crate::cluster::ClusterTable;
use crate::error::TableError;
use crate::realm::Realm;
use crate::table::Table;

/// The group is the central root of a Realm database. It contains all of the
/// tables and their names.
///
/// The main way to interact with the Realm database, is by opening the
/// [`Realm`](crate::Realm::open), and calling
/// [`realm.into_group`][`crate::Realm::into_group`]. The resulting [`Group`]
/// can then be used to access tables.
///
/// ```no_run
/// use realm_db_reader::{Realm, Group};
///
/// let realm = Realm::open("example.realm").unwrap();
/// let group = realm.into_group().unwrap();
///
/// let table = group.get_table(0).unwrap();
/// let row = table.get_row(0).unwrap();
/// ```
#[derive(Debug)]
pub struct Group {
    table_names: Vec<String>,
    inner: GroupInner,
}

#[derive(Debug)]
enum GroupInner {
    /// The pre-cluster file formats: the group top array directly refs the
    /// table name and table ref arrays.
    Legacy {
        tables_array: Array,
    },
    /// The modern (24) file formats: tables are cluster trees, and shared
    /// bookkeeping resolves links between them.
    Modern {
        shared: std::sync::Arc<crate::cluster::GroupSharedInfo>,
    },
}

impl Group {
    #[instrument(level = "debug")]
    pub(crate) fn build(array: Array, realm: std::sync::Arc<Realm>) -> crate::RealmResult<Self> {
        use crate::traits::ArrayLike;

        let table_names: Vec<String> = {
            let array: crate::array::ArrayStringShort = array.get_node(0)?.unwrap();
            <crate::array::ArrayStringShort as ArrayLike<Option<String>>>::get_all(&array)?
                .into_iter()
                .map(|name| name.unwrap_or_default())
                .collect()
        };

        let inner = if realm.is_modern() {
            let refs: Vec<u64> = {
                let tables_array: IntegerArray = array.get_node(1)?.unwrap();
                tables_array.get_all()?
            };
            let shared = ClusterTable::build_shared_info(realm, &refs)?;
            GroupInner::Modern { shared }
        } else {
            let tables_array = array.get_node(1)?.unwrap();
            GroupInner::Legacy { tables_array }
        };

        Ok(Self { table_names, inner })
    }
}

impl Group {
    /// Get the [`Table`] with the given number (starting from 0).
    ///
    /// Panics if the table number is out of bounds.
    #[instrument(level = "debug", skip(self), fields(table_names = ?self.table_names))]
    pub fn get_table(&self, table_number: usize) -> crate::TableResult<Table> {
        if table_number >= self.table_names.len() {
            return Err(TableError::TableNotFound {
                name: format!("<table {table_number}>"),
            });
        }

        let table = match &self.inner {
            GroupInner::Legacy { tables_array } => {
                let table_array = tables_array.get_node(table_number)?.unwrap();
                Table::build_legacy(table_array, table_number)?
            }
            GroupInner::Modern { shared } => {
                Table::build_modern(std::sync::Arc::clone(shared), table_number)
            }
        };

        Ok(table)
    }

    /// Get the [`Table`] with the given name.
    ///
    /// Panics if the table name is not found.
    #[instrument(level = "debug", skip(self), fields(table_names = ?self.table_names))]
    pub fn get_table_by_name(&self, name: &str) -> crate::TableResult<Table> {
        let table_number = self
            .table_names
            .iter()
            .position(|n| n == name)
            .ok_or_else(|| TableError::TableNotFound {
                name: name.to_string(),
            })?;

        self.get_table(table_number)
    }

    /// Get the number of tables in the group.
    pub fn table_count(&self) -> usize {
        self.table_names.len()
    }

    /// Get the name of the table at the given index.
    ///
    /// Panics if the index is out of bounds.
    pub fn get_table_name(&self, index: usize) -> &str {
        &self.table_names[index]
    }

    /// Get the names of all tables in the group.
    pub fn get_table_names(&self) -> &[String] {
        &self.table_names
    }
}
